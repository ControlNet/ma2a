//! CLI argument handling for secret-taking commands and message arguments.

use std::{
    io::Write as _,
    process::{Command, Stdio},
};

#[path = "support/daemon_fixture.rs"]
mod daemon_fixture;

use daemon_fixture::{DaemonFixture, TestResult};

#[test]
fn password_flag_is_refused_by_clap() -> TestResult {
    for args in [
        ["ui", "init", "--password", "argv-probe-marker-one"].as_slice(),
        ["ui", "init", "--password=argv-probe-marker-inline"].as_slice(),
        ["status", "--password=x"].as_slice(),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_ma2a"))
            .args(args)
            .output()?;
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            String::from_utf8(output.stderr)?.contains("--password"),
            "{args:?}"
        );
    }
    Ok(())
}

#[test]
fn space_accept_refuses_extra_positionals_and_removed_flags() -> TestResult {
    for args in [
        ["space", "accept", "raw-ticket"].as_slice(),
        [
            "space",
            "accept",
            "--request-id",
            "01010101010101010101010101010101",
            "raw-ticket",
        ]
        .as_slice(),
        ["space", "accept", "--stdin"].as_slice(),
        ["space", "accept", "--file", "safe.ticket"].as_slice(),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_ma2a"))
            .args(args)
            .output()?;
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
    Ok(())
}

#[test]
fn invitation_from_stdin_is_not_reflected_on_rejection() -> TestResult {
    // Given
    let probe = "ma2ainvite-invalid-probe-marker";
    let mut child = Command::new(env!("CARGO_BIN_EXE_ma2a"))
        .args(["space", "accept"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing child stdin")?
        .write_all(probe.as_bytes())?;

    // When
    let output = child.wait_with_output()?;

    // Then
    assert!(!output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(!stdout.contains(probe));
    assert!(!stderr.contains(probe));
    Ok(())
}

#[test]
fn space_accept_help_and_request_id_are_handled_by_clap() -> TestResult {
    let help = Command::new(env!("CARGO_BIN_EXE_ma2a"))
        .args(["space", "accept", "--help"])
        .output()?;
    assert!(help.status.success());

    let state = DaemonFixture::idle("cli-accept-request-id")?;
    let state_dir = state
        .state_dir()
        .to_str()
        .ok_or("state path is not UTF-8")?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_ma2a"))
        .args([
            "--state-dir",
            state_dir,
            "space",
            "accept",
            "--request-id",
            "01010101010101010101010101010101",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing child stdin")?
        .write_all(b"ma2ainvite-invalid")?;
    let output = child.wait_with_output()?;
    assert_ne!(output.status.code(), Some(2));
    state.shutdown()
}

#[test]
fn message_containing_ma2ainvite_is_not_refused() -> TestResult {
    let state = DaemonFixture::idle("cli-echo-invite-text")?;
    let state_dir = state
        .state_dir()
        .to_str()
        .ok_or("state path is not UTF-8")?;
    for text_args in [
        ["--text", "ma2ainvite1abcdef"].as_slice(),
        ["--text=ma2ainvite1abcdef"].as_slice(),
    ] {
        let mut args = vec![
            "--state-dir",
            state_dir,
            "echo",
            "--endpoint",
            "0000000000000000000000000000000000000000000000000000000000000000",
        ];
        args.extend_from_slice(text_args);
        let output = Command::new(env!("CARGO_BIN_EXE_ma2a"))
            .args(args)
            .output()?;
        assert_ne!(output.status.code(), Some(2), "{text_args:?}");
    }
    state.shutdown()
}
