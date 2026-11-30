//! Cross-platform and Unix unit tests for atomic file publication.

use std::{fs, path::PathBuf};

use ma2a_core::service::{ServiceError, WriteMode};

use super::TempFile;
use crate::files::resolve;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce)?;
        let root = std::env::temp_dir().join(format!(
            "ma2a-commit-{label}-{:016x}",
            u64::from_le_bytes(nonce)
        ));
        fs::create_dir(&root)?;
        Ok(Self(fs::canonicalize(&root)?))
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _removed = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn create_new_and_replace_publish_files_atomically() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempRoot::new("publish")?;

    let dir = resolve::walk(&root.0, &[])?;
    let mut created = TempFile::create(dir.clone(), ".ma2a-write-create.tmp")?;
    created.write(b"first")?;
    created.finalize("target.txt", WriteMode::CreateNew)?;
    assert_eq!(fs::read(root.0.join("target.txt"))?, b"first");
    assert!(!root.0.join(".ma2a-write-create.tmp").exists());

    let mut duplicate = TempFile::create(dir.clone(), ".ma2a-write-dup.tmp")?;
    duplicate.write(b"duplicate")?;
    assert_eq!(
        duplicate.finalize("target.txt", WriteMode::CreateNew),
        Err(ServiceError::AlreadyExists)
    );
    assert_eq!(fs::read(root.0.join("target.txt"))?, b"first");
    assert!(!root.0.join(".ma2a-write-dup.tmp").exists());

    let mut replaced = TempFile::create(dir, ".ma2a-write-replace.tmp")?;
    replaced.write(b"second")?;
    replaced.finalize("target.txt", WriteMode::Replace)?;
    assert_eq!(fs::read(root.0.join("target.txt"))?, b"second");
    assert!(!root.0.join(".ma2a-write-replace.tmp").exists());
    Ok(())
}

#[cfg(unix)]
mod unix {
    use std::{
        fs::{self, Permissions},
        os::unix::fs::PermissionsExt as _,
        path::PathBuf,
    };

    use ma2a_core::service::{ServiceError, WriteMode};

    use super::super::TempFile;
    use crate::files::resolve;

    struct DirGuard(PathBuf);

    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _restored = fs::set_permissions(&self.0, Permissions::from_mode(0o755));
            let _removed = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn replace_and_create_new_preserve_permission_denied_on_read_only_directory()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce)?;
        let root =
            std::env::temp_dir().join(format!("ma2a-commit-ro-{:016x}", u64::from_le_bytes(nonce)));
        fs::create_dir(&root)?;
        let root = fs::canonicalize(&root)?;
        let _guard = DirGuard(root.clone());

        for (index, mode) in [WriteMode::Replace, WriteMode::CreateNew]
            .into_iter()
            .enumerate()
        {
            fs::set_permissions(&root, Permissions::from_mode(0o755))?;
            let dir = resolve::walk(&root, &[])?;
            let mut temp = TempFile::create(dir, &format!(".ma2a-write-{index}.tmp"))?;
            temp.write(b"payload")?;

            fs::set_permissions(&root, Permissions::from_mode(0o555))?;
            let result = temp.finalize(&format!("absent-{index}.txt"), mode);
            assert_eq!(
                result,
                Err(ServiceError::PermissionDenied),
                "mode={mode:?} on absent destination in 0555 directory"
            );
            assert!(!root.join(format!("absent-{index}.txt")).exists());
        }
        Ok(())
    }
}
