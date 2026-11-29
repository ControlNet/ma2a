use std::{
    fs,
    io::{Read as _, Write as _},
    os::unix::{fs::PermissionsExt as _, net::UnixListener},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use ma2a_core::EndpointId;
use ma2a_runtime::ipc::{DaemonIdentity, IpcPaths, RuntimeBoot};

#[tokio::test(flavor = "current_thread")]
async fn prepare_endpoint_keeps_daemon_record_when_reclaim_refuses()
-> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-daemon-reclaim-{}", std::process::id()));
    let _stale = fs::remove_dir_all(&base);
    fs::create_dir(&base)?;
    fs::set_permissions(&base, fs::Permissions::from_mode(0o700))?;
    let paths = IpcPaths::new(&base)?;
    paths.prepare()?;
    fs::write(paths.daemon_record_path(), "previous-record")?;

    let listener = UnixListener::bind(paths.socket_path())?;
    fs::set_permissions(paths.socket_path(), fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let stopped = Arc::new(AtomicBool::new(false));
    let serving = Arc::clone(&stopped);
    let responder = std::thread::spawn(move || -> std::io::Result<()> {
        while !serving.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut header = [0_u8; 12];
                    stream.read_exact(&mut header)?;
                    let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
                    let mut payload = vec![0_u8; usize::try_from(len).unwrap_or(0)];
                    stream.read_exact(&mut payload)?;
                    let reply =
                        br#"{"version":1,"request_id":null,"revision":0,"result":{"type":"handshake"}}"#;
                    stream.write_all(&u32::try_from(reply.len()).unwrap_or(0).to_be_bytes())?;
                    stream.write_all(&header[4..])?;
                    stream.write_all(reply)?;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::yield_now();
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    });

    let mut key = [0_u8; 32];
    key[0] = 1;
    let identity = DaemonIdentity::of_current_process(
        Some("nonce".to_owned()),
        RuntimeBoot::new([1; 16], EndpointId::try_from(key.as_slice())?),
    );
    let result = super::prepare_endpoint(&paths, &identity).await;

    stopped.store(true, Ordering::Relaxed);
    responder.join().map_err(|_| "responder panicked")??;
    let recorded = fs::read_to_string(paths.daemon_record_path())?;
    fs::remove_dir_all(&base)?;

    assert!(
        result.is_err(),
        "reclaim_endpoint must refuse answering socket"
    );
    assert_eq!(recorded, "previous-record");
    Ok(())
}
