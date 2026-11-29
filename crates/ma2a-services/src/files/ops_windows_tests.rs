//! Native Windows tests for late 8.3 alias races in Files rename, remove, and mkdir.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use ma2a_core::service::{RemotePath, ServiceError};

use super::{
    Failure, mkdir, remove, rename,
    windows_hooks::{Stage, install},
};
use crate::files::stop::Stop;

struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _cleanup = fs::remove_dir_all(&self.0);
    }
}

fn temp_root(label: &str) -> Result<Cleanup, Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-ops-{label}-{}", std::process::id()));
    let _stale = fs::remove_dir_all(&base);
    fs::create_dir_all(&base)?;
    Ok(Cleanup(fs::canonicalize(&base)?))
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

fn probe_alias(dir: &Path, name: &str, is_dir: bool) -> Result<String, Box<dyn std::error::Error>> {
    let path = dir.join(name);
    if is_dir {
        fs::create_dir(&path)?;
    } else {
        fs::write(&path, b"probe")?;
    }
    let alias = short_name(&path)?;
    assert_ne!(alias, name);
    if is_dir {
        fs::remove_dir(&path)?;
    } else {
        fs::remove_file(&path)?;
    }
    Ok(alias)
}

#[test]
fn rename_refuses_late_reserved_alias_for_replace_and_no_replace()
-> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("rename-late-dest")?;
    let staging_name = ".ma2a-upload-00112233445566778899aabbccddeeff.part";
    let alias = probe_alias(&root.0, staging_name, false)?;
    let staging = root.0.join(staging_name);
    let src = root.0.join("src.txt");

    for replace in [true, false] {
        fs::write(&src, b"attacker")?;
        let hook_staging = staging.clone();
        let _hook = install(Stage::Rename, &root.0, move || {
            let _written = fs::write(&hook_staging, b"protected-staging");
        });
        let result = rename(&root.0, (&rp("src.txt")?, &rp(&alias)?), replace);
        assert_eq!(result, Err(ServiceError::InvalidPath), "replace={replace}");
        assert_eq!(fs::read(&staging)?, b"protected-staging");
        assert_eq!(fs::read(&src)?, b"attacker");
        fs::remove_file(&staging)?;
        fs::remove_file(&src)?;
    }
    Ok(())
}

#[test]
fn rename_source_alias_swap_does_not_move_staging_file() -> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("rename-src-swap")?;
    let ordinary = root.0.join("ma2a-user-source-file.part");
    fs::write(&ordinary, b"ordinary-src")?;
    let alias = short_name(&ordinary)?;
    let staging = root
        .0
        .join(".ma2a-upload-11223344556677889900aabbccddeeff.part");

    let hook_staging = staging.clone();
    let _hook = install(Stage::Rename, &root.0, move || {
        let _removed = fs::remove_file(&ordinary);
        let _written = fs::write(&hook_staging, b"protected-staging");
    });

    let result = rename(&root.0, (&rp(&alias)?, &rp("stolen.txt")?), false);
    assert!(
        matches!(
            result,
            Err(ServiceError::NotFound | ServiceError::InvalidPath)
        ),
        "unexpected rename result: {result:?}"
    );
    assert_eq!(fs::read(&staging)?, b"protected-staging");
    assert_eq!(short_name(&staging)?, alias);
    assert!(!root.0.join("stolen.txt").exists());
    Ok(())
}

#[test]
fn remove_alias_swap_does_not_delete_staging_file() -> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("remove-swap")?;
    let ordinary = root.0.join("ma2a-user-remove-file.part");
    fs::write(&ordinary, b"ordinary-victim")?;
    let alias = short_name(&ordinary)?;
    let staging = root
        .0
        .join(".ma2a-upload-22334455667788990011aabbccddeeff.part");

    let hook_staging = staging.clone();
    let _hook = install(Stage::Remove, &root.0, move || {
        let _removed = fs::remove_file(&ordinary);
        let _written = fs::write(&hook_staging, b"protected-staging");
    });

    let result = remove(&root.0, &rp(&alias)?, (false, &Stop::default()));
    assert!(
        matches!(
            result,
            Err(Failure {
                error: ServiceError::NotFound | ServiceError::InvalidPath,
                partial: false
            })
        ),
        "unexpected remove result: {result:?}"
    );
    assert_eq!(fs::read(&staging)?, b"protected-staging");
    assert_eq!(short_name(&staging)?, alias);
    Ok(())
}

#[test]
fn mkdir_refuses_late_reserved_alias() -> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("mkdir-late")?;
    let alias = probe_alias(&root.0, ".ma2a-downloads", true)?;
    let downloads = root.0.join(".ma2a-downloads");

    let hook_downloads = downloads.clone();
    let _hook = install(Stage::Mkdir, &root.0, move || {
        let _created = fs::create_dir(&hook_downloads);
    });

    let result = mkdir(&root.0, &rp(&alias)?, false);
    assert_eq!(
        result,
        Err(Failure {
            error: ServiceError::InvalidPath,
            partial: false
        })
    );
    assert!(downloads.is_dir());
    Ok(())
}

#[test]
fn rename_replace_replaces_ordinary_file_and_handles_case_rename()
-> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("rename-ordinary")?;
    fs::write(root.0.join("src.txt"), b"new")?;
    fs::write(root.0.join("dst.txt"), b"old")?;
    rename(&root.0, (&rp("src.txt")?, &rp("dst.txt")?), true)?;
    assert!(!root.0.join("src.txt").exists());
    assert_eq!(fs::read(root.0.join("dst.txt"))?, b"new");

    // Case-only rename in the same directory with replace=true succeeds without losing data.
    rename(&root.0, (&rp("dst.txt")?, &rp("DST.txt")?), true)?;
    assert_eq!(fs::read(root.0.join("DST.txt"))?, b"new");
    Ok(())
}

#[path = "ops_windows_edge_tests.rs"]
mod edge_tests;
