//! Adversarial coverage for the exact local Runtime API v1 boundary.

use std::fmt::Write;

use ma2a_core::{ProtocolError, RequestId};
use ma2a_runtime::api::{
    COMMAND_NAMES, ERROR_NAMES, EVENT_NAMES, LOCAL_API_SCHEMA_JSON, LOCAL_API_SCHEMA_SHA256,
    LOCAL_API_VERSION, MAX_LOCAL_REQUEST_BYTES, RESULT_NAMES, ReplayDecision, RuntimeApiBoundary,
    classify_event_revision, decode_command, dispatch_request, encode_command,
};
use sha2::{Digest, Sha256};

const REQUEST_ID: &str = "000102030405060708090a0b0c0d0e0f";
const ENDPOINT_ID: &str = "5866666666666666666666666666666666666666666666666666666666666666";
const SPACE_ID: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const PROCESS_ID: &str = "f0e1d2c3b4a5968778695a4b3c2d1e0f";

#[derive(Debug, Default)]
struct BoundaryProbe {
    state_reads: usize,
    replay_reads: usize,
    replay_results: usize,
    mutations: usize,
    replay: ReplayDecision,
}

impl RuntimeApiBoundary for BoundaryProbe {
    fn state_revision(&mut self) -> u64 {
        self.state_reads += 1;
        7
    }

    fn replay_decision(
        &mut self,
        _request_id: RequestId,
        _fingerprint: [u8; 32],
    ) -> ReplayDecision {
        self.replay_reads += 1;
        self.replay
    }

    fn execute(
        &mut self,
        _command: &ma2a_runtime::api::Command,
    ) -> Result<ma2a_runtime::api::CommandResult, ProtocolError> {
        self.mutations += 1;
        Ok(ma2a_runtime::api::CommandResult::shutting_down())
    }

    fn replay_result(
        &mut self,
        _request_id: RequestId,
    ) -> Result<ma2a_runtime::api::CommandResult, ProtocolError> {
        self.replay_results += 1;
        Ok(ma2a_runtime::api::CommandResult::shutting_down())
    }
}

#[test]
fn round_trips_every_command_variant_through_the_transport_neutral_codec() {
    let requests = [
        r#"{"version":1,"operation":"handshake"}"#.to_owned(),
        r#"{"version":1,"operation":"status"}"#.to_owned(),
        r#"{"version":1,"operation":"endpoint_info"}"#.to_owned(),
        format!(
            r#"{{"version":1,"operation":"space_create","request_id":"{REQUEST_ID}","name":"ops"}}"#
        ),
        r#"{"version":1,"operation":"space_list"}"#.to_owned(),
        format!(r#"{{"version":1,"operation":"space_show","space_id":"{SPACE_ID}"}}"#),
        format!(
            r#"{{"version":1,"operation":"space_invite","request_id":"{REQUEST_ID}","space_id":"{SPACE_ID}","ttl_ms":300000,"output_path":"/tmp/invite.ticket"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"space_redeem","request_id":"{REQUEST_ID}","invitation":"ticket"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"space_revoke","request_id":"{REQUEST_ID}","space_id":"{SPACE_ID}","peer_endpoint_id":"{ENDPOINT_ID}"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"space_leave","request_id":"{REQUEST_ID}","space_id":"{SPACE_ID}"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"control_sync_status","peer_endpoint_id":"{ENDPOINT_ID}"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"control_sync_trigger","request_id":"{REQUEST_ID}","peer_endpoint_id":"{ENDPOINT_ID}"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"private_relay_configure","request_id":"{REQUEST_ID}","mode":"native_tls","listen":"127.0.0.1:443","public_url":"https://relay.example","served_space_ids":["{SPACE_ID}"],"certificate_path":"/tmp/relay.cert.pem","private_key_path":"/tmp/relay.key.pem"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"private_relay_disable","request_id":"{REQUEST_ID}"}}"#
        ),
        r#"{"version":1,"operation":"private_relay_status"}"#.to_owned(),
        format!(
            r#"{{"version":1,"operation":"public_relay_configure","request_id":"{REQUEST_ID}","url":"https://relay.example"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"public_relay_disable","request_id":"{REQUEST_ID}"}}"#
        ),
        r#"{"version":1,"operation":"public_relay_status"}"#.to_owned(),
        format!(
            r#"{{"version":1,"operation":"echo_call","request_id":"{REQUEST_ID}","target_endpoint_id":"{ENDPOINT_ID}","payload":"hello"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"ui_password_set","request_id":"{REQUEST_ID}","password":"correct horse battery staple"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"ui_password_reset","request_id":"{REQUEST_ID}","password":"new correct horse battery staple"}}"#
        ),
        format!(r#"{{"version":1,"operation":"session_revoke_all","request_id":"{REQUEST_ID}"}}"#),
        format!(
            r#"{{"version":1,"operation":"ui_init","request_id":"{REQUEST_ID}","password":"correct horse battery staple"}}"#
        ),
        r#"{"version":1,"operation":"ui_start","host":"127.0.0.1","port":0}"#.to_owned(),
        r#"{"version":1,"operation":"ui_stop"}"#.to_owned(),
        r#"{"version":1,"operation":"ui_status"}"#.to_owned(),
        r#"{"version":1,"operation":"snapshot_fetch"}"#.to_owned(),
        format!(r#"{{"version":1,"operation":"space_details_fetch","space_id":"{SPACE_ID}"}}"#),
        r#"{"version":1,"operation":"snapshot_stamp"}"#.to_owned(),
        format!(r#"{{"version":1,"operation":"graceful_shutdown","request_id":"{REQUEST_ID}"}}"#),
        format!(
            r#"{{"version":1,"operation":"space_grant","request_id":"{REQUEST_ID}","space_id":"{SPACE_ID}","peer_endpoint_id":"{ENDPOINT_ID}","files_read":true,"files_write":false,"exec":true,"shell":false,"proxy":true,"process":false,"agent":true,"service":true}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"service_expose","request_id":"{REQUEST_ID}","space_id":"{SPACE_ID}","kind":"files_root","root":"docs","path":"/srv/docs","access":"read_only","host":null,"port_start":null,"port_end":null,"agent":null,"service":null}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"service_unexpose","request_id":"{REQUEST_ID}","space_id":"{SPACE_ID}","kind":"proxy","root":null,"host":"*","port_start":8000,"port_end":8080,"agent":null,"service":null}}"#
        ),
        r#"{"version":1,"operation":"service_exposure_list"}"#.to_owned(),
        r#"{"version":1,"operation":"operations_status"}"#.to_owned(),
        format!(
            r#"{{"version":1,"operation":"stream_open","request_id":"{REQUEST_ID}","target_endpoint_id":"{ENDPOINT_ID}","service":"transfer"}}"#
        ),
        r#"{"version":1,"operation":"process_list","after":null}"#.to_owned(),
        format!(r#"{{"version":1,"operation":"process_inspect","process_id":"{PROCESS_ID}"}}"#),
        format!(
            r#"{{"version":1,"operation":"process_terminate","request_id":"{REQUEST_ID}","process_id":"{PROCESS_ID}","grace_ms":5000}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"process_delete","request_id":"{REQUEST_ID}","process_id":"{PROCESS_ID}"}}"#
        ),
    ];

    let operations = requests
        .iter()
        .chain(agent_requests().iter())
        .chain(hosted_requests().iter())
        .map(|request| {
            let command = decode_command(request.as_bytes()).expect("fixture command must decode");
            let encoded = encode_command(&command).expect("typed command must encode");
            let decoded = decode_command(&encoded).expect("encoded command must decode");
            assert_eq!(decoded, command);
            command.operation()
        })
        .collect::<Vec<_>>();

    assert_eq!(operations, COMMAND_NAMES);
}

#[test]
fn replays_same_request_without_executing_mutation() {
    let input = format!(
        "{{\"version\":1,\"operation\":\"ui_password_set\",\"request_id\":\"{REQUEST_ID}\",\"password\":\"correct horse battery staple\"}}"
    );
    let mut boundary = BoundaryProbe {
        replay: ReplayDecision::REPLAY,
        ..BoundaryProbe::default()
    };

    let response = dispatch_request(input.as_bytes(), &mut boundary).expect("replay must succeed");

    assert_eq!(response.revision(), 7);
    assert_eq!(boundary.replay_reads, 1);
    assert_eq!(boundary.replay_results, 1);
    assert_eq!(boundary.state_reads, 1);
    assert_eq!(boundary.mutations, 0);
}

#[test]
fn rejects_version_two_before_any_boundary_callback() {
    // Given
    let input = br#"{"version":2,"operation":"unknown","unexpected":true}"#;
    let mut boundary = BoundaryProbe::default();

    // When
    let error = dispatch_request(input, &mut boundary).expect_err("version 2 must fail");

    // Then
    assert_eq!(error.code(), ProtocolError::VERSION_MISMATCH);
    assert_eq!(boundary.state_reads, 0);
    assert_eq!(boundary.replay_reads, 0);
    assert_eq!(boundary.mutations, 0);
}

#[test]
fn transport_adapter_can_preflight_version_without_runtime_state() {
    // Given
    let input = br#"{"version":9,"operation":"status"}"#;
    let mut boundary = BoundaryProbe::default();

    // When
    let error = dispatch_request(input, &mut boundary).expect_err("version 9 must fail");

    // Then
    assert_eq!(error.code(), ProtocolError::VERSION_MISMATCH);
    assert_eq!(boundary.state_reads, 0);
    assert_eq!(boundary.replay_reads, 0);
    assert_eq!(boundary.replay_results, 0);
    assert_eq!(boundary.mutations, 0);
}

#[test]
fn rejects_unknown_operation_without_revision_change() {
    let input = br#"{"version":1,"operation":"future_operation"}"#;
    let mut boundary = BoundaryProbe::default();

    let error = dispatch_request(input, &mut boundary).expect_err("unknown operation must fail");

    assert_eq!(error.code(), ProtocolError::INVALID_INPUT);
    assert_eq!(boundary.state_reads, 0);
    assert_eq!(boundary.mutations, 0);
}

#[test]
fn rejects_conflicting_request_id_before_mutation_or_revision_read() {
    let input = format!(
        "{{\"version\":1,\"operation\":\"ui_password_set\",\"request_id\":\"{REQUEST_ID}\",\"password\":\"correct horse battery staple\"}}"
    );
    let mut boundary = BoundaryProbe {
        replay: ReplayDecision::CONFLICT,
        ..BoundaryProbe::default()
    };

    let error = dispatch_request(input.as_bytes(), &mut boundary).expect_err("conflict must fail");

    assert_eq!(error.code(), ProtocolError::CONFLICT);
    assert_eq!(boundary.replay_reads, 1);
    assert_eq!(boundary.state_reads, 0);
    assert_eq!(boundary.mutations, 0);
}

#[test]
fn rejects_oversize_input_before_parsing_or_callbacks() {
    let input = vec![b' '; MAX_LOCAL_REQUEST_BYTES + 1];
    let mut boundary = BoundaryProbe::default();

    let error = dispatch_request(&input, &mut boundary).expect_err("oversize input must fail");

    assert_eq!(error.code(), ProtocolError::INVALID_INPUT);
    assert_eq!(boundary.state_reads, 0);
    assert_eq!(boundary.replay_reads, 0);
    assert_eq!(boundary.mutations, 0);
}

#[test]
fn agent_message_commands_accept_escaped_messages_up_to_agent_bound() {
    // Given: a tab-heavy TSV (~11 KiB decoded, >16 KiB JSON-escaped) and a worst-case 12 KiB
    // control-character message (~74 KiB JSON-escaped), both valid AgentMessage payloads.
    let row = format!("{}\n", vec!["x"; 16].join("\t"));
    let tsv = row.repeat(350);
    let worst = "\x01".repeat(ma2a_core::service::MAX_MESSAGE_BYTES);
    for content in [tsv, worst] {
        assert!(
            ma2a_core::service::AgentMessage::text(ma2a_core::service::MessageRole::User, &content)
                .is_ok()
        );
        let submit = serde_json::json!({
            "version": 1,
            "operation": "agent_task_submit",
            "request_id": REQUEST_ID,
            "agent": "reviewer",
            "message": {"role": "user", "parts": [{"kind": "text", "content": content}]},
        })
        .to_string();
        assert!(submit.len() > MAX_LOCAL_REQUEST_BYTES);
        let send = serde_json::json!({
            "version": 1,
            "operation": "agent_task_send",
            "request_id": REQUEST_ID,
            "task_id": PROCESS_ID,
            "message": {"role": "user", "parts": [{"kind": "text", "content": content}]},
        })
        .to_string();
        assert!(send.len() > MAX_LOCAL_REQUEST_BYTES);

        // When / Then: both submit and continuation decode and re-encode cleanly.
        for request in [submit, send] {
            let decoded =
                decode_command(request.as_bytes()).expect("valid agent message must decode");
            let encoded = encode_command(&decoded).expect("valid agent message must encode");
            assert_eq!(decode_command(&encoded), Ok(decoded));
        }
    }

    // Non-agent commands still obey the 16 KiB request bound.
    let padded_status = format!(
        r#"{{"version":1,"operation":"status"}}{}"#,
        " ".repeat(MAX_LOCAL_REQUEST_BYTES)
    );
    let mut boundary = BoundaryProbe::default();
    let error = dispatch_request(padded_status.as_bytes(), &mut boundary)
        .expect_err("oversized non-agent command must fail");
    assert_eq!(error.code(), ProtocolError::INVALID_INPUT);
    assert_eq!(boundary.state_reads, 0);
    assert_eq!(boundary.mutations, 0);

    // Agent message commands remain bounded by MAX_LOCAL_AGENT_REQUEST_BYTES.
    let padded_submit = format!(
        r#"{{"version":1,"operation":"agent_task_submit","request_id":"{REQUEST_ID}","agent":"reviewer","message":{{"role":"user","parts":[{{"kind":"text","content":"hi"}}]}}}}{}"#,
        " ".repeat(ma2a_runtime::api::MAX_LOCAL_AGENT_REQUEST_BYTES)
    );
    let error = dispatch_request(padded_submit.as_bytes(), &mut boundary)
        .expect_err("agent submit past agent request bound must fail");
    assert_eq!(error.code(), ProtocolError::INVALID_INPUT);
    assert_eq!(boundary.state_reads, 0);
    assert_eq!(boundary.mutations, 0);
}

#[test]
fn freezes_version_variants_gap_policy_and_schema_hash() {
    assert_eq!(LOCAL_API_VERSION, 1);
    assert_eq!(COMMAND_NAMES.len(), 59);
    assert_eq!(RESULT_NAMES.len(), 55);
    assert_eq!(ERROR_NAMES.len(), 9);
    assert_eq!(
        ERROR_NAMES,
        [
            ProtocolError::VERSION_MISMATCH.name(),
            ProtocolError::INVALID_INPUT.name(),
            ProtocolError::UNAUTHORIZED.name(),
            ProtocolError::NOT_FOUND.name(),
            ProtocolError::CONFLICT.name(),
            ProtocolError::EXPIRED.name(),
            ProtocolError::ROLLBACK.name(),
            ProtocolError::UNAVAILABLE.name(),
            ProtocolError::INTERNAL.name(),
        ]
    );
    assert_eq!(EVENT_NAMES.len(), 9);
    assert!(classify_event_revision(10, 11).may_apply());
    assert!(classify_event_revision(10, 12).requires_resnapshot());
    assert!(classify_event_revision(10, 10).requires_resnapshot());
    let digest = Sha256::digest(LOCAL_API_SCHEMA_JSON);
    let actual_hash = digest
        .iter()
        .fold(String::with_capacity(64), |mut output, byte| {
            write!(&mut output, "{byte:02x}").expect("writing to String cannot fail");
            output
        });
    assert_eq!(actual_hash, LOCAL_API_SCHEMA_SHA256);
}

#[test]
fn generated_types_embed_the_exact_machine_contract() {
    let generated = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../web/src/api/generated.ts"
    ));
    let schema_prefix = "export const LOCAL_API_SCHEMA_JSON = `";
    let generated_schema = generated
        .split_once(schema_prefix)
        .and_then(|(_, remainder)| remainder.split_once('`'))
        .map(|(schema, _)| schema);
    assert_eq!(generated_schema, Some(LOCAL_API_SCHEMA_JSON));
    assert!(generated.contains(LOCAL_API_SCHEMA_SHA256));
    let protocol_doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/protocol/local-api-v1.md"
    ));
    assert!(
        protocol_doc.contains(LOCAL_API_SCHEMA_SHA256),
        "docs/protocol/local-api-v1.md pins a stale schema hash"
    );
    for command in COMMAND_NAMES {
        assert!(generated.contains(command));
    }
    for event in EVENT_NAMES {
        assert!(generated.contains(event));
    }
    let generated_types = generated.replacen(LOCAL_API_SCHEMA_JSON, "", 1);
    assert!(!generated_types.contains("authorized_via"));
    assert!(!generated_types.contains("\"private_key\""));
    assert!(!generated_types.contains("session_bearer"));
    assert!(!generated_types.contains("invite_secret"));
}

#[test]
fn schema_request_bounds_match_parser_and_command_limits() {
    let schema: serde_json::Value =
        serde_json::from_str(LOCAL_API_SCHEMA_JSON).expect("schema JSON must parse");
    let default_bound = schema
        .pointer("/bounds/request_bytes")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .expect("schema.bounds.request_bytes must be a usize");
    assert_eq!(default_bound, MAX_LOCAL_REQUEST_BYTES);

    let exceptions = schema
        .pointer("/bounds/request_bytes_exceptions")
        .and_then(serde_json::Value::as_object)
        .expect("schema.bounds.request_bytes_exceptions must describe per-operation exceptions");
    assert_eq!(exceptions.len(), 2);
    for operation in ["agent_task_submit", "agent_task_send"] {
        let bound = exceptions
            .get(operation)
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .expect("exception operation must specify an integer byte bound");
        assert_eq!(bound, ma2a_runtime::api::MAX_LOCAL_AGENT_REQUEST_BYTES);
    }

    // Valid escaped Agent messages exceeding the default bound decode within the advertised limit.
    let content = "\t".repeat(12_000);
    let submit = serde_json::json!({
        "version": 1,
        "operation": "agent_task_submit",
        "request_id": REQUEST_ID,
        "agent": "reviewer",
        "message": {"role": "user", "parts": [{"kind": "text", "content": content}]},
    })
    .to_string();
    let send = serde_json::json!({
        "version": 1,
        "operation": "agent_task_send",
        "request_id": REQUEST_ID,
        "task_id": PROCESS_ID,
        "message": {"role": "user", "parts": [{"kind": "text", "content": content}]},
    })
    .to_string();
    for (operation, request) in [("agent_task_submit", submit), ("agent_task_send", send)] {
        let bound = usize::try_from(exceptions[operation].as_u64().expect("bound")).expect("usize");
        assert!(request.len() > default_bound && request.len() <= bound);
        let decoded = decode_command(request.as_bytes()).expect("escaped agent command must parse");
        assert_eq!(
            encode_command(&decoded).expect("must re-encode").len(),
            request.len()
        );
    }

    // Ordinary commands remain bounded by schema.bounds.request_bytes.
    let ordinary = format!(
        r#"{{"version":1,"operation":"status"}}{}"#,
        " ".repeat(default_bound)
    );
    assert!(ordinary.len() > default_bound);
    assert_eq!(
        decode_command(ordinary.as_bytes())
            .expect_err("ordinary command above default bound must fail")
            .code(),
        ProtocolError::INVALID_INPUT
    );
}

/// Every `agent_*` command, in inventory order.
fn agent_requests() -> Vec<String> {
    vec![
        format!(
            r#"{{"version":1,"operation":"agent_define","request_id":"{REQUEST_ID}","agent":"reviewer","description":"reviews","program":"/usr/bin/reviewer","args":["--serve"],"cwd":null,"env":[{{"name":"MODE","value":"strict"}}],"tools":["files","agent"],"max_tasks":2}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"agent_undefine","request_id":"{REQUEST_ID}","agent":"reviewer"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"agent_start","request_id":"{REQUEST_ID}","agent":"reviewer"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"agent_stop","request_id":"{REQUEST_ID}","agent":"reviewer"}}"#
        ),
        r#"{"version":1,"operation":"agent_list","after":null}"#.to_owned(),
        format!(
            r#"{{"version":1,"operation":"agent_task_list","agent":"reviewer","after":"{PROCESS_ID}"}}"#
        ),
        format!(r#"{{"version":1,"operation":"agent_task_inspect","task_id":"{PROCESS_ID}"}}"#),
        format!(
            r#"{{"version":1,"operation":"agent_task_events","task_id":"{PROCESS_ID}","after":3}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"agent_task_artifact_read","task_id":"{PROCESS_ID}","name":"report.txt","offset":4096}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"agent_task_submit","request_id":"{REQUEST_ID}","agent":"reviewer","message":{{"role":"user","parts":[{{"kind":"text","content":"review"}},{{"kind":"data","content":"{{\"depth\":2}}"}}]}}}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"agent_task_send","request_id":"{REQUEST_ID}","task_id":"{PROCESS_ID}","message":{{"role":"user","parts":[{{"kind":"text","content":"more"}}]}}}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"agent_task_cancel","request_id":"{REQUEST_ID}","task_id":"{PROCESS_ID}"}}"#
        ),
    ]
}

/// Every hosted-service command, in inventory order.
fn hosted_requests() -> Vec<String> {
    vec![
        format!(
            r#"{{"version":1,"operation":"service_register","request_id":"{REQUEST_ID}","service":"example","manifest":{{"description":"An example.","max_calls":2,"versions":[{{"version":1,"operations":[{{"name":"echo","interaction":"unary"}}]}},{{"version":2,"operations":[{{"name":"echo","interaction":"unary"}},{{"name":"count","interaction":"stream"}}]}}]}}}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"service_unregister","request_id":"{REQUEST_ID}","service":"example"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"service_start","request_id":"{REQUEST_ID}","service":"example"}}"#
        ),
        format!(
            r#"{{"version":1,"operation":"service_stop","request_id":"{REQUEST_ID}","service":"example"}}"#
        ),
        r#"{"version":1,"operation":"service_hosted_list","after":null}"#.to_owned(),
        r#"{"version":1,"operation":"service_attach","service":"example"}"#.to_owned(),
        format!(
            r#"{{"version":1,"operation":"service_accept","service":"example","call_id":"{PROCESS_ID}"}}"#
        ),
    ]
}
