//! Native Windows resolver tests for 8.3 short names of reserved entries.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use ma2a_core::service::{FileKind, RemotePath, ServiceError};

use crate::files::{
    ops,
    resolve::{self, is_runtime_reserved},
    stop::Stop,
};

fn temp_root(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-resolve-{label}-{}", std::process::id()));
    let _stale = fs::remove_dir_all(&base);
    fs::create_dir_all(&base)?;
    Ok(base)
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

fn rp(path: &str) -> Result<RemotePath, Box<dyn std::error::Error>> {
    Ok(RemotePath::parse(&format!("docs:/{path}"))?)
}

fn assert_reserved_file_refused(
    root: &Path,
    short: &str,
    ordinary: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let p = rp(short)?;
    assert_eq!(ops::stat(root, &p), Err(ServiceError::InvalidPath));
    assert_eq!(
        resolve::regular_file(root, &p).err(),
        Some(ServiceError::InvalidPath)
    );
    assert_eq!(
        resolve::destination(root, &p).err(),
        Some(ServiceError::InvalidPath)
    );
    assert_eq!(
        ops::rename(root, (&p, &rp("stolen")?), false),
        Err(ServiceError::InvalidPath)
    );
    assert_eq!(
        ops::rename(root, (&rp(ordinary)?, &p), true),
        Err(ServiceError::InvalidPath)
    );
    assert_eq!(
        ops::remove(root, &p, (false, &Stop::default()))
            .err()
            .map(|f| f.error),
        Some(ServiceError::InvalidPath)
    );
    Ok(())
}

#[test]
fn short_names_of_reserved_directories_are_refused() -> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("8dot3-dir")?;
    let downloads = root.join(".ma2a-downloads");
    fs::create_dir(&downloads)?;
    fs::write(downloads.join("helper.part"), b"secret-helper")?;

    let ordinary_name = "ordinary long directory";
    let ordinary = root.join(ordinary_name);
    fs::create_dir(&ordinary)?;
    fs::write(ordinary.join("inside.txt"), b"inside")?;

    let short_downloads = short_name(&downloads)?;
    let short_ordinary = short_name(&ordinary)?;
    assert_ne!(short_downloads, ".ma2a-downloads");
    assert!(!is_runtime_reserved(&short_downloads));
    assert_ne!(short_ordinary, ordinary_name);

    assert_eq!(
        resolve::walk(&root, std::slice::from_ref(&short_downloads)).err(),
        Some(ServiceError::InvalidPath)
    );
    assert_eq!(
        resolve::directory(&root, &rp(&short_downloads)?).err(),
        Some(ServiceError::InvalidPath)
    );
    assert_eq!(
        resolve::regular_file(&root, &rp(&format!("{short_downloads}/helper.part"))?).err(),
        Some(ServiceError::InvalidPath)
    );
    assert_eq!(
        ops::stat(&root, &rp(&short_downloads)?),
        Err(ServiceError::InvalidPath)
    );
    assert_eq!(
        ops::stat(&root, &rp(".ma2a-downloads")?),
        Err(ServiceError::InvalidPath)
    );
    assert_eq!(
        ops::mkdir(&root, &rp(&short_downloads)?, false).err(),
        Some(ServiceError::InvalidPath.into())
    );
    assert_eq!(
        ops::remove(&root, &rp(&short_downloads)?, (true, &Stop::default()))
            .err()
            .map(|f| f.error),
        Some(ServiceError::InvalidPath)
    );
    for private in [&downloads, &root.join(&short_downloads)] {
        assert_eq!(
            resolve::walk(private, &[]).err(),
            Some(ServiceError::InvalidPath)
        );
    }

    assert!(resolve::directory(&root, &rp(ordinary_name)?).is_ok());
    assert!(resolve::directory(&root, &rp(&short_ordinary)?).is_ok());
    assert!(resolve::regular_file(&root, &rp(&format!("{short_ordinary}/inside.txt"))?).is_ok());
    assert_eq!(fs::read(downloads.join("helper.part"))?, b"secret-helper");
    fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn short_names_of_staging_files_are_refused() -> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("8dot3-file")?;
    let upload_name = ".ma2a-upload-00112233445566778899aabbccddeeff.part";
    let write_name = ".ma2a-write-0011223344556677.tmp";
    let ordinary_name = "ordinary long document.txt";
    let (upload, write_tmp, ordinary) = (
        root.join(upload_name),
        root.join(write_name),
        root.join(ordinary_name),
    );
    fs::write(&upload, b"staging-bytes")?;
    fs::write(&write_tmp, b"write-bytes")?;
    fs::write(&ordinary, b"ordinary")?;

    let (short_upload, short_write, short_ordinary) = (
        short_name(&upload)?,
        short_name(&write_tmp)?,
        short_name(&ordinary)?,
    );
    for (short, long) in [(&short_upload, upload_name), (&short_write, write_name)] {
        assert_ne!(short, long);
        assert!(!is_runtime_reserved(short));
    }
    assert_ne!(short_ordinary, ordinary_name);

    assert_reserved_file_refused(&root, &short_upload, ordinary_name)?;
    assert_reserved_file_refused(&root, &short_write, ordinary_name)?;
    assert_eq!(
        ops::stat(&root, &rp(upload_name)?),
        Err(ServiceError::InvalidPath)
    );
    assert!(resolve::regular_file(&root, &rp(ordinary_name)?).is_ok());
    assert!(resolve::regular_file(&root, &rp(&short_ordinary)?).is_ok());
    assert_eq!(fs::read(&upload)?, b"staging-bytes");
    assert_eq!(fs::read(&write_tmp)?, b"write-bytes");
    fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn ordinary_junction_is_statable_while_reserved_junction_is_refused()
-> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("junction")?;
    let (outside, ordinary_link, reserved_link) = (
        root.join("outside"),
        root.join("ordinary-junction"),
        root.join(".ma2a-downloads"),
    );
    fs::create_dir(&outside)?;
    for link in [&ordinary_link, &reserved_link] {
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([link, &outside])
            .stdout(std::process::Stdio::null())
            .status()?;
        assert!(status.success(), "{status}");
    }

    let short_reserved = short_name(&reserved_link)?;
    assert_ne!(short_reserved, ".ma2a-downloads");
    assert_eq!(
        ops::stat(&root, &rp(&short_reserved)?),
        Err(ServiceError::InvalidPath)
    );
    let stat = ops::stat(&root, &rp("ordinary-junction")?)?;
    assert!(matches!(
        stat,
        ma2a_core::service::FilesResult::Metadata(entry) if entry.kind == FileKind::Symlink
    ));

    fs::remove_dir(&ordinary_link)?;
    fs::remove_dir(&reserved_link)?;
    fs::remove_dir_all(&root)?;
    Ok(())
}
