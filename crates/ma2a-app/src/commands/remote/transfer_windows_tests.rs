use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use ma2a_runtime::ipc::IpcPaths;

use crate::AppError;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> io::Result<Self> {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ma2a-transfer-win-{label}-{}-{id}",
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
async fn file_get_rejects_trailing_period_destination_and_keeps_existing_file() -> TestResult {
    let dir = TempDir::new("trailing-period")?;
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir)?;
    let paths = IpcPaths::new(&state_dir)?;

    let work = dir.path().join("work");
    fs::create_dir_all(&work)?;
    let report = work.join("report");
    fs::write(&report, b"original")?;
    let dotted = work.join("report.");

    for force in [false, true] {
        let result = super::get((&paths, "peer"), ("docs:/file", &dotted), (false, force)).await;
        match result {
            Err(AppError::Invalid(message)) => {
                assert!(
                    !message.contains("local file exists"),
                    "force={force}: must reject invalid Windows filename, not claim file exists: {message}"
                );
            }
            other => {
                return Err(io::Error::other(format!(
                    "force={force}: expected AppError::Invalid, got {other:?}"
                ))
                .into());
            }
        }
    }

    assert_eq!(fs::read(&report)?, b"original");
    let entries = fs::read_dir(&work)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<io::Result<Vec<_>>>()?;
    assert_eq!(entries, vec!["report".to_owned()]);
    Ok(())
}
