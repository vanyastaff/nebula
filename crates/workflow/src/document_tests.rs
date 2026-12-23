use serde_json::json;

use super::*;

fn document(schema_version: Option<u64>, parameters: Value) -> Value {
    let mut document = json!({
        "id": "wf_01HZZZZZZZZZZZZZZZZZZZZZZZ",
        "name": "orders",
        "version": {"major": 1, "minor": 0, "patch": 0},
        "nodes": [
            {"id": "load", "name": "Load", "plugin_key": "core", "action_key": "echo"},
            {
                "id": "send", "name": "Send", "plugin_key": "core", "action_key": "echo",
                "parameters": parameters
            }
        ],
        "connections": [],
        "created_at": "2026-12-23T00:00:00Z",
        "updated_at": "2026-12-23T00:00:00Z"
    });
    if let Some(version) = schema_version {
        document["schema_version"] = version.into();
    }
    document
}

fn tagged() -> Value {
    json!({
        "body": {"type": "literal", "value": {"type": "expression", "expr": "data"}},
        "broken": {"type": "expression", "expr": "{{ 1 + }}"},
        "id": {"type": "expression", "expr": " {{ $input.id }} "},
        "order": {"type": "reference", "node_key": "load", "output_path": "/body/id"},
        "raw": {"type": "expression", "expr": "$input.id + 1"},
        "subject": {"type": "expression", "expr": "Order {{ $input.id }}"},
        "title": {"type": "template", "template": "{{ $input.id }}"}
    })
}

#[test]
fn a_document_of_format_2_keeps_its_meaning() {
    for version in [Some(2), None] {
        let mut upgraded = document(version, tagged());
        upgrade_document(&mut upgraded).unwrap();
        assert_eq!(upgraded["schema_version"], CURRENT_SCHEMA_VERSION);
        assert_eq!(
            upgraded["nodes"][1]["parameters"],
            json!({
                "data": {
                    "body": {"type": "expression", "expr": "data"},
                    "broken": null, "id": null, "order": null,
                    "raw": null, "subject": null, "title": null
                },
                "sources": [
                    {"kind": "expression", "path": "/broken", "text": "{{ 1 + }}"},
                    {"kind": "expression", "path": "/id", "text": "$input.id"},
                    {"kind": "reference", "path": "/order", "node": "load", "output": "/body/id"},
                    {"kind": "expression", "path": "/raw", "text": "$input.id + 1"},
                    {"kind": "template", "path": "/subject", "text": "Order {{ $input.id }}"},
                    {"kind": "template", "path": "/title", "text": "{{ $input.id }}"}
                ]
            })
        );
        let read = WorkflowDefinition::from_document(document(version, tagged())).unwrap();
        assert_eq!(read, serde_json::from_str(&upgraded.to_string()).unwrap());
        assert!(read.nodes[0].parameters.is_empty());

        let again = upgraded.clone();
        upgrade_document(&mut upgraded).unwrap();
        assert_eq!(upgraded, again, "a second upgrade changes nothing");
    }
}

#[test]
fn other_formats_are_left_alone() {
    for version in [1, 3, 4] {
        let mut other = document(Some(version), tagged());
        upgrade_document(&mut other).unwrap();
        assert_eq!(other, document(Some(version), tagged()));
    }
    for mut odd in [
        json!("text"),
        json!({"nodes": 5, "schema_version": 3}),
        json!({"schema_version": 3}),
    ] {
        let before = odd.clone();
        upgrade_document(&mut odd).unwrap();
        assert_eq!(odd, before);
        check_document_parameters(&odd).unwrap();
    }
}

#[test]
fn a_parameter_that_cannot_be_upgraded_is_named_and_nothing_changes() {
    for parameter in [
        json!({"type": "model", "prompt": "secret words"}),
        json!({"type": "literal"}),
        json!({"type": "reference", "node_key": "not a key", "output_path": ""}),
        json!({"type": "reference", "node_key": "load", "output_path": "body.id"}),
        json!("secret words"),
    ] {
        let mut parameters = tagged();
        parameters["a/b"] = parameter;
        let mut broken = document(Some(2), parameters);
        let before = broken.clone();
        let error = upgrade_document(&mut broken).unwrap_err().to_string();
        assert!(
            error.starts_with("/nodes/send/parameters/a~1b: "),
            "{error}"
        );
        assert!(!error.contains("secret"), "{error}");
        assert_eq!(broken, before);
    }
}

#[test]
fn a_broken_record_is_told_by_its_address() {
    let source = |fields: Value| json!({"data": {"a": null, "b": "secret"}, "sources": [fields]});
    for (parameters, address, code) in [
        (json!("secret"), "", "WORKFLOW:PARAMETERS_RECORD"),
        (json!({"a": 1}), "/a", "WORKFLOW:PARAMETERS_RECORD"),
        (
            json!({"data": "secret"}),
            "/data",
            "WORKFLOW:PARAMETERS_RECORD",
        ),
        (
            json!({"sources": {}}),
            "/sources",
            "WORKFLOW:PARAMETERS_RECORD",
        ),
        (
            source(json!({"kind": "secret", "path": "/a"})),
            "/sources/0",
            "WORKFLOW:PARAMETERS_RECORD",
        ),
        (
            source(json!({"kind": "expression", "path": "/b", "text": "1"})),
            "/b",
            "WORKFLOW:PARAMETERS_SOURCE",
        ),
        (
            source(json!({"kind": "expression", "path": "", "text": "1"})),
            "",
            "WORKFLOW:PARAMETERS_SOURCE",
        ),
    ] {
        let document = document(Some(3), parameters);
        let error = check_document_parameters(&document).unwrap_err();
        assert_eq!(nebula_error::Classify::code(&error).as_str(), code);
        let told = error.to_string();
        assert!(
            told.starts_with(&format!("/nodes/send/parameters{address}: ")),
            "{told}"
        );
        assert!(!told.contains("secret"), "{told}");
        assert_eq!(
            WorkflowDefinition::from_document(document)
                .unwrap_err()
                .to_string(),
            told
        );
    }
}

#[test]
fn a_draft_is_checked_before_it_is_complete() {
    check_document_parameters(&json!({"nodes": [{"parameters": {"data": {"a": 1}}}, 5]})).unwrap();
    let error = check_document_parameters(&json!({"nodes": [{}, {"parameters": 5}]}));
    assert!(
        error
            .unwrap_err()
            .to_string()
            .starts_with("/nodes/1/parameters: ")
    );
    assert!(matches!(
        WorkflowDefinition::from_document(json!({"nodes": []})),
        Err(DocumentError::Decode(_))
    ));
}
