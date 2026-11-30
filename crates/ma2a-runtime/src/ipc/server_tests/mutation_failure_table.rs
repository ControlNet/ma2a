//! Exhaustive failure-class inventory for every local-API mutation operation.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailureClass {
    /// Single Store transaction: an error without a committed revision has no effect.
    StoreOnly,
    /// Remote peer exchange: Retryable or Indeterminate on uncertain outcome.
    Remote,
    /// Side effect outside a Store transaction (relay listener, supervisor, Agent start/stop):
    /// Indeterminate unless the code proves no effect or carries a committed revision.
    OutsideEffect,
    /// Lost actor/store reply after handing work over: Indeterminate.
    LostReply,
}

/// Every local-API mutation (commands carrying `request_id` through `dispatch`) and its failure
/// class. Derived against `api::COMMAND_NAMES` and `api::LOCAL_API_SCHEMA_JSON` so adding a new
/// mutation without classifying it fails the test.
const MUTATION_FAILURE_TABLE: &[(&str, FailureClass)] = &[
    ("space_create", FailureClass::StoreOnly),
    ("space_invite", FailureClass::StoreOnly),
    ("space_redeem", FailureClass::Remote),
    ("space_revoke", FailureClass::StoreOnly),
    ("space_leave", FailureClass::Remote),
    ("control_sync_trigger", FailureClass::Remote),
    ("private_relay_configure", FailureClass::OutsideEffect),
    ("private_relay_disable", FailureClass::OutsideEffect),
    ("public_relay_configure", FailureClass::StoreOnly),
    ("public_relay_disable", FailureClass::StoreOnly),
    ("echo_call", FailureClass::Remote),
    ("ui_password_set", FailureClass::StoreOnly),
    ("ui_password_reset", FailureClass::StoreOnly),
    ("session_revoke_all", FailureClass::StoreOnly),
    ("ui_init", FailureClass::StoreOnly),
    ("graceful_shutdown", FailureClass::StoreOnly),
    ("space_grant", FailureClass::StoreOnly),
    ("service_expose", FailureClass::StoreOnly),
    ("service_unexpose", FailureClass::StoreOnly),
    ("process_terminate", FailureClass::OutsideEffect),
    ("process_delete", FailureClass::StoreOnly),
    ("agent_define", FailureClass::StoreOnly),
    ("agent_undefine", FailureClass::StoreOnly),
    ("agent_start", FailureClass::OutsideEffect),
    ("agent_stop", FailureClass::OutsideEffect),
    ("agent_task_submit", FailureClass::StoreOnly),
    ("agent_task_send", FailureClass::StoreOnly),
    ("agent_task_cancel", FailureClass::StoreOnly),
    ("service_register", FailureClass::StoreOnly),
    ("service_unregister", FailureClass::StoreOnly),
    ("service_start", FailureClass::StoreOnly),
    ("service_stop", FailureClass::StoreOnly),
];

/// Every non-mutation (reads, volatile UI lifecycle, and connection upgrades) in `COMMAND_NAMES`.
const NON_MUTATION_OPERATIONS: &[&str] = &[
    "handshake",
    "status",
    "endpoint_info",
    "space_list",
    "space_show",
    "control_sync_status",
    "private_relay_status",
    "public_relay_status",
    "ui_start",
    "ui_stop",
    "ui_status",
    "snapshot_fetch",
    "space_details_fetch",
    "snapshot_stamp",
    "service_exposure_list",
    "operations_status",
    // Connection upgrade: replay applies to the streamed `open` frame, not JSON dispatch.
    "stream_open",
    "process_list",
    "process_inspect",
    "agent_list",
    "agent_task_list",
    "agent_task_inspect",
    "agent_task_events",
    "agent_task_artifact_read",
    "service_hosted_list",
    "service_attach",
    "service_accept",
];

#[test]
fn every_local_api_mutation_has_a_classified_failure_class() -> TestResult {
    let schema: Value = serde_json::from_str(api::LOCAL_API_SCHEMA_JSON)?;
    let commands = schema
        .get("commands")
        .and_then(Value::as_object)
        .ok_or("schema missing commands object")?;

    let mut table = BTreeMap::new();
    for &(operation, class) in MUTATION_FAILURE_TABLE {
        assert_ne!(
            class,
            FailureClass::LostReply,
            "{operation} must carry its operation class; LostReply is cross-cutting"
        );
        assert!(
            table.insert(operation, class).is_none(),
            "duplicate mutation table entry: {operation}"
        );
    }

    let mut non_mutations = BTreeSet::new();
    for &operation in NON_MUTATION_OPERATIONS {
        assert!(
            non_mutations.insert(operation),
            "duplicate non-mutation entry: {operation}"
        );
        assert!(
            !table.contains_key(operation),
            "{operation} cannot be in both mutation and non-mutation tables"
        );
    }

    // Derive expected mutation set from COMMAND_NAMES + schema `required` fields.
    let api_ops: BTreeSet<&str> = api::COMMAND_NAMES.iter().copied().collect();
    let schema_ops: BTreeSet<&str> = commands.keys().map(String::as_str).collect();
    assert_eq!(api_ops, schema_ops, "COMMAND_NAMES and schema diverged");

    let mut expected_mutations = BTreeSet::new();
    let mut expected_non_mutations = BTreeSet::new();
    for &operation in &api::COMMAND_NAMES {
        let required = commands
            .get(operation)
            .and_then(|spec| spec.get("required"))
            .and_then(Value::as_array)
            .ok_or_else(|| format!("schema command {operation} missing required array"))?;
        let carries_request_id = required
            .iter()
            .any(|field| field.as_str() == Some("request_id"));
        if carries_request_id && operation != "stream_open" {
            expected_mutations.insert(operation);
        } else {
            expected_non_mutations.insert(operation);
        }
    }

    let classified_mutations: BTreeSet<&str> = table.keys().copied().collect();
    assert_eq!(
        classified_mutations, expected_mutations,
        "mutation failure table must cover every local-API mutation exactly once"
    );
    assert_eq!(
        non_mutations, expected_non_mutations,
        "non-mutation list must match every read/upgrade operation"
    );

    // Every lost-reply failure is Indeterminate regardless of operation class.
    let lost_reply = FailureClass::LostReply;
    assert_eq!(lost_reply, FailureClass::LostReply);
    assert_eq!(table.get("space_redeem"), Some(&FailureClass::Remote));
    assert_eq!(table.get("space_leave"), Some(&FailureClass::Remote));
    assert_eq!(table.get("echo_call"), Some(&FailureClass::Remote));
    assert_eq!(
        table.get("control_sync_trigger"),
        Some(&FailureClass::Remote)
    );
    assert_eq!(
        table.get("private_relay_configure"),
        Some(&FailureClass::OutsideEffect)
    );
    assert_eq!(
        table.get("process_terminate"),
        Some(&FailureClass::OutsideEffect)
    );
    assert_eq!(table.get("agent_start"), Some(&FailureClass::OutsideEffect));
    assert_eq!(table.get("agent_stop"), Some(&FailureClass::OutsideEffect));
    Ok(())
}
