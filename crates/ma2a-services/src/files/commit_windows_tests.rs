//! Native Windows publication tests for late 8.3 alias collisions.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use ma2a_core::service::{RemotePath, ServiceError, WriteMode};

use super::TempFile;
use crate::files::{content, resolve};

struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _cleanup = fs::remove_dir_all(&self.0);
    }
}

fn temp_root(label: &str) -> Result<Cleanup, Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-commit-{label}-{}", std::process::id()));
    let _stale = fs::remove_dir_all(&base);
    fs::create_dir_all(&base)?;
    Ok(Cleanup(base))
}

fn short_name(path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let escaped = path.display().to_string().replace('\'', "''");
    let script = format!(
        "$fso = New-Object -ComObject Scripting.FileSystemObject; \
         if (Test-Path -LiteralPath '{escaped}' -PathType Container) {{ \
             $fso.GetFolder('{escaped}').ShortName \
         }} else {{ \
             $fso.GetFile('{escaped}').ShortName \
         }}"
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .output()?;
    if !output.status.success() {
        return Err(format!("short name query failed: {}", output.status).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn rp(name: &str) -> Result<RemotePath, Box<dyn std::error::Error>> {
    Ok(RemotePath::parse(&format!("docs:/{name}"))?)
}

#[test]
fn write_refuses_late_alias_to_protected_staging_file() -> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("late-write")?;
    let staging = root
        .0
        .join(".ma2a-upload-00112233445566778899aabbccddeeff.part");
    fs::write(&staging, b"probe")?;
    let alias = short_name(&staging)?;
    assert_ne!(alias, ".ma2a-upload-00112233445566778899aabbccddeeff.part");
    fs::remove_file(&staging)?;

    // Destination is absent at admission.
    let prepared = content::prepare_write(&root.0, &rp(&alias)?, WriteMode::Replace)?;

    // Meanwhile another upload creates a protected staging file whose 8.3 name matches `alias`.
    fs::write(&staging, b"protected-staging")?;
    assert_eq!(short_name(&staging)?, alias);

    let committed = content::commit_write(prepared, b"attacker-overwrite", WriteMode::Replace);
    assert_eq!(committed, Err(ServiceError::InvalidPath));
    assert_eq!(fs::read(&staging)?, b"protected-staging");
    Ok(())
}

#[test]
fn finalize_refuses_late_alias_for_create_new_and_replace() -> Result<(), Box<dyn std::error::Error>>
{
    let root = temp_root("late-finalize")?;
    let staging = root
        .0
        .join(".ma2a-upload-aabbccddeeff00112233445566778899.part");
    fs::write(&staging, b"probe")?;
    let alias = short_name(&staging)?;
    fs::remove_file(&staging)?;

    for mode in [WriteMode::Replace, WriteMode::CreateNew] {
        let remote = rp(&alias)?;
        let (parent, name, existing) = resolve::destination(&root.0, &remote)?;
        assert!(existing.is_none());
        let mut temp = TempFile::create(parent, ".ma2a-write-caller.tmp")?;
        temp.write(b"attacker-payload")?;

        fs::write(&staging, b"protected-staging")?;
        assert_eq!(short_name(&staging)?, alias);

        let result = temp.finalize(name, mode);
        assert_eq!(result, Err(ServiceError::InvalidPath), "mode={mode:?}");
        assert_eq!(fs::read(&staging)?, b"protected-staging");
        fs::remove_file(&staging)?;
    }

    // Late collision with an ordinary file still succeeds under Replace.
    let ordinary = rp("ordinary.txt")?;
    let (parent, name, existing) = resolve::destination(&root.0, &ordinary)?;
    assert!(existing.is_none());
    let mut temp = TempFile::create(parent, ".ma2a-write-ordinary.tmp")?;
    temp.write(b"new-bytes")?;
    fs::write(root.0.join("ordinary.txt"), b"old-bytes")?;
    temp.finalize(name, WriteMode::Replace)?;
    assert_eq!(fs::read(root.0.join("ordinary.txt"))?, b"new-bytes");

    // Late collision with a directory is refused as IsADirectory.
    let dir_target = rp("late-dir")?;
    let (parent, name, _) = resolve::destination(&root.0, &dir_target)?;
    let mut temp = TempFile::create(parent, ".ma2a-write-dir.tmp")?;
    temp.write(b"payload")?;
    fs::create_dir(root.0.join("late-dir"))?;
    assert_eq!(
        temp.finalize(name, WriteMode::Replace),
        Err(ServiceError::IsADirectory)
    );
    Ok(())
}

#[test]
fn write_refuses_alias_matching_own_write_staging_file() -> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("self-alias")?;
    let probe = root.0.join(".ma2a-write-00112233445566778899aabb.tmp");
    fs::write(&probe, b"probe")?;
    let alias = short_name(&probe)?;
    fs::remove_file(&probe)?;

    let prepared = content::prepare_write(&root.0, &rp(&alias)?, WriteMode::Replace)?;
    let committed = content::commit_write(prepared, b"self-overwrite", WriteMode::Replace);
    assert_eq!(committed, Err(ServiceError::InvalidPath));
    Ok(())
}

struct DenyWriteGuard(PathBuf);

impl Drop for DenyWriteGuard {
    fn drop(&mut self) {
        let _restored = set_deny_write(&self.0, false);
    }
}

fn set_deny_write(dir: &Path, deny: bool) -> Result<(), Box<dyn std::error::Error>> {
    let mut command = Command::new("icacls");
    command.arg(dir);
    if deny {
        command.args(["/deny", "*S-1-1-0:(WD,AD)"]);
    } else {
        command.args(["/remove:d", "*S-1-1-0"]);
    }
    let status = command.stdout(std::process::Stdio::null()).status()?;
    if !status.success() {
        return Err(format!("icacls failed on {}: {status}", dir.display()).into());
    }
    Ok(())
}

#[test]
fn create_new_and_replace_handle_permission_denied_and_late_reserved_directory()
-> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("late-dir-alias")?;
    let downloads = root.0.join(".ma2a-downloads");
    fs::create_dir(&downloads)?;
    let alias = short_name(&downloads)?;
    assert_ne!(alias, ".ma2a-downloads");
    fs::remove_dir(&downloads)?;

    // When link/rename fails with PermissionDenied while a reserved alias exists, CreateNew
    // still re-checks and reports InvalidPath rather than PermissionDenied.
    let remote = rp(&alias)?;
    let (parent, name, existing) = resolve::destination(&root.0, &remote)?;
    assert!(existing.is_none());
    let mut temp = TempFile::create(parent, ".ma2a-write-late-dir.tmp")?;
    temp.write(b"payload")?;
    fs::create_dir(&downloads)?;
    assert_eq!(short_name(&downloads)?, alias);
    {
        set_deny_write(&root.0, true)?;
        let _restore = DenyWriteGuard(root.0.clone());
        let result = temp.finalize(name, WriteMode::CreateNew);
        assert_eq!(result, Err(ServiceError::InvalidPath));
        assert!(downloads.is_dir());
    }
    fs::remove_dir(&downloads)?;

    // When the destination is absent and the directory denies publication, Replace preserves
    // PermissionDenied instead of looping into AlreadyExists.
    let absent = rp("absent.txt")?;
    let (parent, name, existing) = resolve::destination(&root.0, &absent)?;
    assert!(existing.is_none());
    let mut temp = TempFile::create(parent, ".ma2a-write-ro-dir.tmp")?;
    temp.write(b"payload")?;
    {
        set_deny_write(&root.0, true)?;
        let _restore = DenyWriteGuard(root.0.clone());
        assert_eq!(
            temp.finalize(name, WriteMode::Replace),
            Err(ServiceError::PermissionDenied)
        );
        assert!(!root.0.join("absent.txt").exists());
    }

    // A late ordinary directory reports AlreadyExists under CreateNew, never PermissionDenied.
    let ordinary = rp("ordinary-late-dir")?;
    let (parent, name, existing) = resolve::destination(&root.0, &ordinary)?;
    assert!(existing.is_none());
    let mut temp = TempFile::create(parent, ".ma2a-write-ord-dir.tmp")?;
    temp.write(b"payload")?;
    fs::create_dir(root.0.join("ordinary-late-dir"))?;
    assert_eq!(
        temp.finalize(name, WriteMode::CreateNew),
        Err(ServiceError::AlreadyExists)
    );
    Ok(())
}

#[path = "commit_windows_replace_tests.rs"]
mod replace_tests;
