//! Windows-specific tests for invitation destination validation.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use ma2a_core::ProtocolError;

use super::{Destination, check_destination};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> io::Result<Self> {
        let path =
            std::env::temp_dir().join(format!("ma2a-invite-win-{label}-{}", std::process::id()));
        let _stale = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _removed = fs::remove_dir_all(&self.0);
    }
}

fn names(directory: &Path) -> io::Result<Vec<std::ffi::OsString>> {
    fs::read_dir(directory)?
        .map(|entry| Ok(entry?.file_name()))
        .collect()
}

#[test]
fn destination_open_refuses_invalid_windows_names_without_staging()
-> Result<(), Box<dyn std::error::Error>> {
    let base = TempDir::new("invalid-names")?;
    let sub = base.path().join("sub");
    fs::create_dir(&sub)?;

    let bad_leaf_names = [
        "ticket.",
        "ticket ",
        "ticket..",
        "ticket .",
        "CON",
        "NUL.txt",
        "ticket:ads",
        "bad<name",
        "bad>name",
        "bad\"name",
        "bad|name",
        "bad?name",
        "bad*name",
        "bad\x01name",
        "bad\tname",
    ];
    for name in bad_leaf_names {
        let path = base.path().join(name).to_string_lossy().into_owned();
        assert_eq!(
            check_destination(&path),
            Err(ProtocolError::INVALID_INPUT),
            "check_destination must refuse {name:?}"
        );
        assert_eq!(
            Destination::open(&path).err(),
            Some(ProtocolError::INVALID_INPUT),
            "Destination::open must refuse {name:?}"
        );
    }

    for ancestor in ["sub.", "sub ", "sub:ads", "sub?"] {
        let path = base
            .path()
            .join(ancestor)
            .join("ticket")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            check_destination(&path),
            Err(ProtocolError::INVALID_INPUT),
            "check_destination must refuse ancestor {ancestor:?}"
        );
        assert_eq!(
            Destination::open(&path).err(),
            Some(ProtocolError::INVALID_INPUT),
            "Destination::open must refuse ancestor {ancestor:?}"
        );
    }

    assert_eq!(names(base.path())?, ["sub"]);
    assert!(names(&sub)?.is_empty());
    Ok(())
}
