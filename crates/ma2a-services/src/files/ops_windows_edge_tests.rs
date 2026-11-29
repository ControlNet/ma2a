//! Native Windows edge-case tests for Files mkdir, rename, and reparse removal.

use std::{fs, path::Path, process::Command};

use ma2a_core::service::{FilesResult, ServiceError};

use super::{probe_alias, rp, temp_root};
use crate::files::ops::{
    Failure, mkdir,
    windows_hooks::{Stage, install},
};

fn deny_everyone(path: &Path, rights: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let mut command = Command::new("icacls");
    command.arg(path);
    match rights {
        Some(rights) => command.args(["/deny", &format!("*S-1-1-0:({rights})")]),
        None => command.args(["/remove:d", "*S-1-1-0"]),
    };
    let status = command.stdout(std::process::Stdio::null()).status()?;
    if !status.success() {
        return Err(format!("icacls failed on {}: {status}", path.display()).into());
    }
    Ok(())
}

#[test]
fn mkdir_parents_rechecks_collisions_and_late_reserved_aliases()
-> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("mkdir-parents-edge")?;
    let existing = root.0.join("existing");
    fs::create_dir(&existing)?;

    deny_everyone(&root.0, Some("AD"))?;
    let existing_result = mkdir(&root.0, &rp("existing")?, true);
    let absent_result = mkdir(&root.0, &rp("absent")?, true);
    deny_everyone(&root.0, None)?;

    assert_eq!(existing_result, Ok(FilesResult::Done));
    assert_eq!(
        absent_result,
        Err(Failure {
            error: ServiceError::PermissionDenied,
            partial: false,
        })
    );

    let alias = probe_alias(&root.0, ".ma2a-downloads", true)?;
    let downloads = root.0.join(".ma2a-downloads");
    let hook_downloads = downloads.clone();
    let _hook = install(Stage::Mkdir, &root.0, move || {
        let _created = fs::create_dir(&hook_downloads);
    });
    let late = mkdir(&root.0, &rp(&format!("{alias}/child"))?, true);
    assert_eq!(
        late,
        Err(Failure {
            error: ServiceError::InvalidPath,
            partial: false,
        })
    );
    assert!(downloads.is_dir());
    Ok(())
}
