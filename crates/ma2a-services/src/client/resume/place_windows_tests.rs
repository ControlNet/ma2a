use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use super::super::{PRIVATE_DIRECTORY, Partial, partial_path};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> io::Result<Self> {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ma2a-place-win-{label}-{}-{id}",
            std::process::id()
        ));
        let _removed = fs::remove_dir_all(&path);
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

#[tokio::test]
async fn trailing_period_and_space_destinations_are_rejected_without_touching_existing_file()
-> TestResult {
    use std::os::windows::ffi::OsStringExt as _;

    let dir = TempDir::new("reserved")?;
    let report = dir.path().join("report");
    fs::write(&report, b"original")?;

    let bad_names = [
        "report.",
        "report ",
        "report..",
        "CON",
        "NUL.txt",
        "report:stream",
        "report.:stream",
        "CON:foo",
        "NUL:bar",
    ];
    for bad in bad_names {
        let destination = dir.path().join(bad);
        assert_eq!(
            partial_path(&destination).err().map(|e| e.kind()),
            Some(ErrorKind::InvalidInput),
            "{bad}: partial_path must reject Windows reserved/trailing-dot/space/ADS name"
        );
        for resume in [false, true] {
            let opened = Partial::open(&destination, "peer docs:/file", resume).await;
            assert_eq!(
                opened.err().map(|e| e.kind()),
                Some(ErrorKind::InvalidInput),
                "{bad} (resume={resume}): Partial::open must reject destination"
            );
        }
    }

    let unpaired = std::ffi::OsString::from_wide(&[
        u16::from(b'C'),
        u16::from(b'O'),
        u16::from(b'N'),
        u16::from(b'.'),
        0xD800,
    ]);
    let nested_paths = [
        dir.path().join("sub.").join("report"),
        dir.path().join("sub:ads").join("report"),
        dir.path().join(&unpaired),
    ];
    for nested in nested_paths {
        assert_eq!(
            partial_path(&nested).err().map(|e| e.kind()),
            Some(ErrorKind::InvalidInput),
            "{nested:?}: partial_path must reject invalid Windows component"
        );
        assert_eq!(
            Partial::open(&nested, "peer docs:/file", false)
                .await
                .err()
                .map(|e| e.kind()),
            Some(ErrorKind::InvalidInput),
            "{nested:?}: Partial::open must reject invalid Windows component"
        );
    }

    assert_eq!(fs::read(&report)?, b"original");
    let entries = fs::read_dir(dir.path())?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<io::Result<Vec<_>>>()?;
    assert_eq!(entries, vec!["report".to_owned()]);
    assert!(!dir.path().join(PRIVATE_DIRECTORY).exists());
    Ok(())
}

#[tokio::test]
async fn windows_wildcard_and_control_char_destinations_are_rejected_without_touching_existing_file()
-> TestResult {
    let dir = TempDir::new("wildcards")?;
    let important = dir.path().join("important.txt");
    fs::write(&important, b"original")?;

    let bad_names = [
        "<",
        ">",
        "important\"",
        "important<",
        "important>",
        "bad|name",
        "bad?name",
        "bad*name",
        "bad\x01name",
        "bad\tname",
    ];
    for bad in bad_names {
        let destination = dir.path().join(bad);
        assert_eq!(
            partial_path(&destination).err().map(|e| e.kind()),
            Some(ErrorKind::InvalidInput),
            "{bad:?}: partial_path must reject Windows-invalid character"
        );
        for resume in [false, true] {
            let opened = Partial::open(&destination, "peer docs:/file", resume).await;
            assert_eq!(
                opened.err().map(|e| e.kind()),
                Some(ErrorKind::InvalidInput),
                "{bad:?} (resume={resume}): Partial::open must reject Windows-invalid character"
            );
        }
    }

    let nested = dir.path().join("sub\"").join("report");
    assert_eq!(
        partial_path(&nested).err().map(|e| e.kind()),
        Some(ErrorKind::InvalidInput)
    );
    assert_eq!(
        Partial::open(&nested, "peer docs:/file", false)
            .await
            .err()
            .map(|e| e.kind()),
        Some(ErrorKind::InvalidInput)
    );

    assert_eq!(fs::read(&important)?, b"original");
    let entries = fs::read_dir(dir.path())?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<io::Result<Vec<_>>>()?;
    assert_eq!(entries, vec!["important.txt".to_owned()]);
    assert!(!dir.path().join(PRIVATE_DIRECTORY).exists());
    Ok(())
}
