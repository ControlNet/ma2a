use std::sync::atomic::{AtomicU64, Ordering};

use ma2a_core::ProtocolError;
use serde_json::Value;

use crate::api::{self, Command};

use super::{
    IpcError, IpcPaths,
    framing::{FrameRef, read_reply, write_frame},
    platform,
};

static NEXT_CORRELATION: AtomicU64 = AtomicU64::new(1);

mod lifecycle;
mod snapshot;
mod stream;

pub use stream::{LinkReader, LinkWriter, LocalStream, MAX_LINK_MESSAGE_BYTES, StreamUpgrade};

#[cfg(all(test, unix))]
#[path = "client_deadline_tests.rs"]
mod deadline_tests;

/// Exact-version client for the current user's local daemon.
#[derive(Clone, Debug)]
pub struct LocalApiClient {
    paths: IpcPaths,
}

impl LocalApiClient {
    /// Creates a client for the supplied private transport paths.
    pub const fn new(paths: IpcPaths) -> Self {
        Self { paths }
    }

    #[cfg(all(test, windows))]
    pub(crate) fn pipe_name(&self) -> String {
        format!(
            "ma2a-{}",
            super::directory_identity(self.paths.state_dir()).to_hex()
        )
    }

    /// Performs a handshake when required and sends one typed command.
    ///
    /// # Errors
    /// Returns a transport, version, correlation, or local API error.
    pub async fn call(&self, command: &Command) -> Result<Vec<u8>, IpcError> {
        if command.operation() != "handshake" {
            let handshake = handshake_command()?;
            let response = self.roundtrip(&handshake).await?;
            validate_handshake(&response)?;
        }
        self.roundtrip(command).await
    }

    /// Reports whether an exact-version daemon answers the private handshake.
    pub async fn is_live(&self) -> bool {
        self.probe().await.is_ok()
    }

    /// Verifies that an exact-version daemon answers the private handshake.
    ///
    /// # Errors
    /// Returns a transport error or [`IpcError::VersionMismatch`].
    pub async fn probe(&self) -> Result<(), IpcError> {
        let command = handshake_command();
        match command {
            Ok(command) => self
                .roundtrip(&command)
                .await
                .and_then(|response| validate_handshake(&response)),
            Err(error) => Err(error),
        }
    }

    async fn roundtrip(&self, command: &Command) -> Result<Vec<u8>, IpcError> {
        let payload = api::encode_command(command)?;
        self.roundtrip_bounded(&payload, api::request_limit(command))
            .await
    }

    async fn roundtrip_payload(&self, payload: &[u8]) -> Result<Vec<u8>, IpcError> {
        self.roundtrip_bounded(payload, api::MAX_LOCAL_REQUEST_BYTES)
            .await
    }

    async fn roundtrip_bounded(&self, payload: &[u8], maximum: usize) -> Result<Vec<u8>, IpcError> {
        let correlation = NEXT_CORRELATION.fetch_add(1, Ordering::Relaxed);
        let mut stream = platform::connect(&self.paths).await?;
        write_frame(
            &mut stream,
            FrameRef {
                correlation,
                payload,
                maximum,
            },
        )
        .await?;
        let response = read_reply(&mut stream, api::MAX_LOCAL_RESPONSE_BYTES).await?;
        if response.correlation != correlation {
            return Err(IpcError::CorrelationMismatch);
        }
        let value: Value =
            serde_json::from_slice(&response.payload).map_err(|_| IpcError::InvalidFrame)?;
        if value.get("type").and_then(Value::as_str) == Some("snapshot_fragment") {
            let request: Value =
                serde_json::from_slice(payload).map_err(|_| IpcError::InvalidFrame)?;
            let expected = match request.get("operation").and_then(Value::as_str) {
                Some("snapshot_fetch") => "snapshot",
                Some("space_list") => "spaces",
                _ => return Err(IpcError::InvalidFrame),
            };
            return snapshot::assemble(&mut stream, (correlation, expected), response.payload)
                .await;
        }
        Ok(response.payload)
    }
}

fn handshake_command() -> Result<Command, IpcError> {
    let request = format!(
        r#"{{"version":{},"operation":"handshake"}}"#,
        api::LOCAL_API_VERSION
    );
    api::decode_command(request.as_bytes()).map_err(Into::into)
}

/// Accepts this version's handshake answer.
///
/// A daemon of this version that is too busy to answer, because every business slot is taken,
/// says `unavailable`; that is reported as such, not as a version mismatch. Any other answer
/// is one.
fn validate_handshake(response: &[u8]) -> Result<(), IpcError> {
    let value: Value = serde_json::from_slice(response).map_err(|_| IpcError::VersionMismatch)?;
    if value.get("version").and_then(Value::as_u64) != Some(u64::from(api::LOCAL_API_VERSION)) {
        return Err(IpcError::VersionMismatch);
    }
    if value.pointer("/result/type").and_then(Value::as_str) == Some("handshake") {
        return Ok(());
    }
    if value.get("error").and_then(Value::as_str) == Some(ProtocolError::UNAVAILABLE.name()) {
        return Err(IpcError::Api(api::ApiError::new(
            ProtocolError::UNAVAILABLE,
        )));
    }
    Err(IpcError::VersionMismatch)
}

#[cfg(test)]
mod tests {
    use ma2a_core::ProtocolError;

    use super::{IpcError, validate_handshake};
    use crate::api;

    #[test]
    fn a_busy_daemon_of_this_version_is_not_a_version_mismatch() {
        let version = api::LOCAL_API_VERSION;
        let busy = format!(r#"{{"version":{version},"error":"unavailable"}}"#);
        assert!(matches!(
            validate_handshake(busy.as_bytes()),
            Err(IpcError::Api(error)) if error.code() == ProtocolError::UNAVAILABLE
        ));
        let other = format!(r#"{{"version":{},"error":"unavailable"}}"#, version + 1);
        let refused = format!(r#"{{"version":{version},"error":"invalid_input"}}"#);
        for mismatch in [other.as_str(), refused.as_str(), "not json"] {
            assert!(matches!(
                validate_handshake(mismatch.as_bytes()),
                Err(IpcError::VersionMismatch)
            ));
        }
    }
}
