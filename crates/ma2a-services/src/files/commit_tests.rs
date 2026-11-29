//! Cross-platform and Unix unit tests for atomic file publication.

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
