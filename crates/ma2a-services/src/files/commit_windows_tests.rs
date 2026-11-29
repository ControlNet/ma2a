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
