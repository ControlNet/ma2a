//! Native Windows edge-case tests for Files mkdir, rename, and reparse removal.

use std::{
    ffi::{OsStr, OsString},
    fs,
    path::Path,
    process::Command,
};

use ma2a_core::service::{FilesResult, ServiceError};

use super::{probe_alias, rp, temp_root};
use crate::files::{
    ops::{
        Failure, mkdir, remove, rename,
        windows_hooks::{Stage, install},
    },
    stop::Stop,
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

fn set_non_surrogate_reparse_point(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let text = dir.to_string_lossy();
    let stripped = text.strip_prefix(r"\\?\").unwrap_or(&text);
    let escaped = stripped.replace('\'', "''");
    let script = format!(
        r#"
Add-Type -TypeDefinition @"
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
public static class Ma2aOpsReparseHelper {{
    const uint GENERIC_WRITE = 0x40000000;
    const uint FILE_SHARE_READ = 1;
    const uint FILE_SHARE_WRITE = 2;
    const uint FILE_SHARE_DELETE = 4;
    const uint OPEN_EXISTING = 3;
    const uint FILE_FLAG_BACKUP_SEMANTICS = 0x02000000;
    const uint FILE_FLAG_OPEN_REPARSE_POINT = 0x00200000;
    const uint FSCTL_SET_REPARSE_POINT = 0x000900A4;

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateFileW(string name, uint access, uint share, IntPtr sa, uint disp, uint flags, IntPtr tmpl);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool DeviceIoControl(IntPtr handle, uint code, byte[] inBuf, int inSize, IntPtr outBuf, int outSize, out int returned, IntPtr overlapped);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool CloseHandle(IntPtr handle);

    public static void SetNonSurrogate(string path) {{
        IntPtr h = CreateFileW(path, GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, IntPtr.Zero, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, IntPtr.Zero);
        if (h == new IntPtr(-1)) throw new Win32Exception(Marshal.GetLastWin32Error());
        try {{
            byte[] buf = new byte[24];
            buf[0] = 0x42;
            byte[] guid = new Guid("7c2c4c6e-9e6a-4f7c-8a5c-112233445566").ToByteArray();
            Array.Copy(guid, 0, buf, 8, 16);
            int returned;
            if (!DeviceIoControl(h, FSCTL_SET_REPARSE_POINT, buf, buf.Length, IntPtr.Zero, 0, out returned, IntPtr.Zero)) {{
                throw new Win32Exception(Marshal.GetLastWin32Error());
            }}
        }} finally {{
            CloseHandle(h);
        }}
    }}
}}
"@
[Ma2aOpsReparseHelper]::SetNonSurrogate('{escaped}')
"#
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "set_non_surrogate_reparse_point failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

#[test]
fn remove_recursive_deletes_top_level_non_surrogate_reparse_dir_as_leaf()
-> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("top-reparse-remove")?;
    let reparse = root.0.join("reparse_dir");
    fs::create_dir(&reparse)?;
    set_non_surrogate_reparse_point(&reparse)?;

    let result = remove(&root.0, &rp("reparse_dir")?, (true, &Stop::default()));
    assert_eq!(result, Ok(FilesResult::Done));
    assert!(!reparse.exists());
    Ok(())
}

#[test]
fn rename_no_replace_rejects_self_and_case_only_rename_with_already_exists()
-> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("rename-self-noreplace")?;
    let file = root.0.join("case.txt");
    fs::write(&file, b"keep")?;

    assert_eq!(
        rename(&root.0, (&rp("case.txt")?, &rp("case.txt")?), false),
        Err(ServiceError::AlreadyExists)
    );
    assert_eq!(
        rename(&root.0, (&rp("case.txt")?, &rp("CASE.TXT")?), false),
        Err(ServiceError::AlreadyExists)
    );
    assert_eq!(
        crate::windows_files::actual_entry_name(&root.0, OsStr::new("case.txt"))?,
        Some(OsString::from("case.txt"))
    );
    assert_eq!(fs::read(&file)?, b"keep");
    Ok(())
}
