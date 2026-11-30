//! Recursive machine-schema checks for every Rust local API wire value.

#[path = "support/fixtures.rs"]
mod fixtures;
#[path = "support/schema_types.rs"]
mod schema_types;
#[path = "support/schema_validator.rs"]
mod schema_validator;

use ma2a_core::ProtocolError;
use ma2a_runtime::api::{
    ApiError, ApiResponse, ERROR_NAMES, LOCAL_API_SCHEMA_JSON, RESULT_NAMES, decode_command,
    encode_command, encode_error, encode_event, encode_response,
};
use schema_validator::SchemaValidator;
use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn every_command_serialization_recursively_matches_the_machine_schema() -> TestResult {
    let validator = SchemaValidator::new(LOCAL_API_SCHEMA_JSON)?;
    let mut operations = Vec::new();
    for command in fixtures::commands()? {
        let encoded = encode_command(&command)?;
        let value: Value = serde_json::from_slice(&encoded)?;
        validator.command(&value)?;
        operations.push(command.operation());
    }
    assert_eq!(operations, ma2a_runtime::api::COMMAND_NAMES);
    Ok(())
}

#[test]
fn every_result_and_success_envelope_recursively_matches_the_machine_schema() -> TestResult {
    let validator = SchemaValidator::new(LOCAL_API_SCHEMA_JSON)?;
    let mut result_types = Vec::new();
    for result in fixtures::results()? {
        result_types.push(result.result_type());
        let response = ApiResponse::new(None, 7, result);
        let encoded = encode_response(&response)?;
        let value: Value = serde_json::from_slice(&encoded)?;
        validator.response("success", &value)?;
    }
    assert_eq!(result_types, RESULT_NAMES);
    Ok(())
}

#[test]
fn every_error_envelope_recursively_matches_the_machine_schema() -> TestResult {
    let validator = SchemaValidator::new(LOCAL_API_SCHEMA_JSON)?;
    let errors = [
        decode_command(br#"{"version":2,"operation":"handshake"}"#)
            .expect_err("version 2 must fail"),
        decode_command(br#"{"version":1,"operation":"unknown"}"#)
            .expect_err("unknown operation must fail"),
        ApiError::from(ProtocolError::UNAUTHORIZED),
        ApiError::from(ProtocolError::NOT_FOUND),
        ApiError::from(ProtocolError::CONFLICT),
        ApiError::from(ProtocolError::EXPIRED),
        ApiError::from(ProtocolError::ROLLBACK),
        ApiError::from(ProtocolError::UNAVAILABLE),
        ApiError::from(ProtocolError::INTERNAL),
    ];
    for (error, expected) in errors.into_iter().zip(ERROR_NAMES) {
        assert_eq!(error.code().name(), expected);
        let encoded = encode_error(error)?;
        let value: Value = serde_json::from_slice(&encoded)?;
        validator.response("error", &value)?;
    }
    Ok(())
}

#[test]
fn every_event_serialization_recursively_matches_the_machine_schema() -> TestResult {
    let validator = SchemaValidator::new(LOCAL_API_SCHEMA_JSON)?;
    for event in fixtures::events()? {
        let encoded = encode_event(&event)?;
        let value: Value = serde_json::from_slice(&encoded)?;
        validator.event(&value)?;
    }
    Ok(())
}
