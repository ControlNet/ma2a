//! How local API refusals become adapter refusals.

use ma2a_core::ProtocolError;
use ma2a_runtime::{
    api::{AGENT_UNAVAILABLE_REMEDIATION, ApiError, TASK_ENDED_REMEDIATION},
    ipc::IpcError,
};
use serde_json::json;

use super::{Refusal, refused};
use crate::AppError;

#[test]
fn a_message_to_an_ended_task_is_told_apart_from_a_reused_request() {
    let error =
        |remediation| json!({"version": 1, "error": "conflict", "remediation": remediation});
    assert_eq!(
        refused(&error(json!(TASK_ENDED_REMEDIATION))),
        Some(Refusal::named("task_ended"))
    );
    assert_eq!(
        refused(&error(json!(null))),
        Some(Refusal::named("conflict"))
    );
    // A stopped Agent answers `conflict` too, told apart the same way.
    assert_eq!(
        refused(&error(json!(AGENT_UNAVAILABLE_REMEDIATION))),
        Some(Refusal::named("agent_unavailable"))
    );
    assert_eq!(refused(&json!({"version": 1, "result": {}})), None);
}

#[test]
fn local_api_errors_keep_their_protocol_error_name_in_refusals() {
    let invalid = AppError::Ipc(IpcError::Api(ApiError::from(ProtocolError::INVALID_INPUT)));
    assert_eq!(Refusal::from(invalid), Refusal::named("invalid_input"));
    let busy = AppError::Ipc(IpcError::Api(ApiError::from(ProtocolError::UNAVAILABLE)));
    assert_eq!(Refusal::from(busy), Refusal::named("unavailable"));
    let mismatch = AppError::Ipc(IpcError::VersionMismatch);
    assert_eq!(Refusal::from(mismatch), Refusal::named("unavailable"));
}
