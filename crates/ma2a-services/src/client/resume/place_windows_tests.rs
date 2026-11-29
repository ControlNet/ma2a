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
    let dir = TempDir::new("reserved")?;
    let report = dir.path().join("report");
    fs::write(&report, b"original")?;

    let nested = dir.path().join("sub.").join("report");
    let bad_names = ["report.", "report ", "report..", "CON", "NUL.txt"];
    for bad in bad_names {
        let destination = dir.path().join(bad);
        assert_eq!(
            partial_path(&destination).err().map(|e| e.kind()),
            Some(ErrorKind::InvalidInput),
            "{bad}: partial_path must reject Windows reserved/trailing-dot/space name"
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

    assert_eq!(fs::read(&report)?, b"original");
    let entries = fs::read_dir(dir.path())?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<io::Result<Vec<_>>>()?;
    assert_eq!(entries, vec!["report".to_owned()]);
    assert!(!dir.path().join(PRIVATE_DIRECTORY).exists());
    Ok(())
}
