use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use tokio::io::AsyncWriteExt as _;

use super::Partial;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> io::Result<Self> {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ma2a-publish-win-{label}-{}-{id}",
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

fn probe_short_name(dir: &Path, long_name: &str) -> io::Result<String> {
    use std::os::windows::process::CommandExt as _;

    let probe = dir.join(long_name);
    fs::write(&probe, b"probe")?;
    let output = std::process::Command::new("cmd")
        .env("MA2A_TARGET", &probe)
        .raw_arg(r#"/C for %I in ("%MA2A_TARGET%") do @echo %~snxI"#)
        .output()?;
    fs::remove_file(&probe)?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "cmd short-name lookup failed: {}",
            output.status
        )));
    }
    let short = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if short.is_empty() || short.eq_ignore_ascii_case(long_name) {
        return Err(io::Error::other(format!(
            "volume did not assign an 8.3 short name to {long_name}"
        )));
    }
    Ok(short)
}

#[tokio::test]
async fn late_short_alias_during_replace_publish_is_refused_without_overwriting() -> TestResult {
    for (label, long_name) in [
        ("ordinary", "report-long-name.txt"),
        (
            "staging",
            ".ma2a-upload-00112233445566778899aabbccddeeff.part",
        ),
    ] {
        let dir = TempDir::new(label)?;
        let short_name = probe_short_name(dir.path(), long_name)?;
        let short_path = dir.path().join(&short_name);
        let long_path = dir.path().join(long_name);

        let mut partial = Partial::open(&short_path, "peer docs:/file", false).await?;
        partial.sink().0.write_all(b"download-payload").await?;

        let late_target = long_path.clone();
        let published = partial
            .finish_with_before_publish_hook(true, move || {
                let _written = fs::write(&late_target, b"unleased-keep");
            })
            .await;

        assert_eq!(
            published.err().map(|error| error.kind()),
            Some(ErrorKind::WouldBlock),
            "{label}: late 8.3 alias ({short_name} -> {long_name}) must be refused on replace"
        );
        assert_eq!(
            fs::read(&long_path)?,
            b"unleased-keep",
            "{label}: late file taking the 8.3 alias must not be overwritten"
        );
    }
    Ok(())
}

#[tokio::test]
async fn late_unicode_case_variant_during_replace_publish_succeeds() -> TestResult {
    let dir = TempDir::new("unicode-replace")?;
    let lower = dir.path().join("caf\u{00e9}.txt");
    let upper = dir.path().join("CAF\u{00c9}.txt");

    let mut partial = Partial::open(&lower, "peer docs:/cafe", false).await?;
    partial.sink().0.write_all(b"new-cafe").await?;

    let late_upper = upper.clone();
    partial
        .finish_with_before_publish_hook(true, move || {
            let _written = fs::write(&late_upper, b"old-cafe");
        })
        .await?;

    assert_eq!(fs::read(&lower)?, b"new-cafe");
    Ok(())
}
