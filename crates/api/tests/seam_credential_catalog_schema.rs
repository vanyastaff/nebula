//! credential-schema validation seam (V3 + #6): the credential-type catalog is populated
//! from the `CredentialSchemaPort` (`json_schema()` produced behind the
//! seam); the api-owned public projection strips `x-nebula-root-rules` +
//! predicate operands before the wire. No port ⇒ honest 503.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::{
    create_state_with_queue_no_credential_port, create_test_jwt,
    http_helpers::{auth_get, body_string},
};
use nebula_api::{
    ApiConfig, app,
    ports::credential_schema::{
        CredentialCapabilityFlags, CredentialSchemaPort, CredentialTypeDescriptor,
    },
};
use tower::ServiceExt;

const TYPES_PATH: &str = "/api/v1/credentials/types";

/// Yields one credential type whose raw `schema_json` deliberately
/// contains `x-nebula-root-rules` + a predicate-bearing mode operand, to
/// prove the api projection strips them (#6).
struct OneTypePort;

impl CredentialSchemaPort for OneTypePort {
    fn list_types(&self) -> Vec<CredentialTypeDescriptor> {
        vec![self.descriptor()]
    }
    fn get_type(&self, k: &str) -> Option<CredentialTypeDescriptor> {
        (k == "api_key").then(|| self.descriptor())
    }
}

impl OneTypePort {
    fn descriptor(&self) -> CredentialTypeDescriptor {
        CredentialTypeDescriptor {
            key: "api_key".to_owned(),
            name: "API Key".to_owned(),
            description: "Static API key".to_owned(),
            auth_pattern: "SecretToken".to_owned(),
            capabilities: CredentialCapabilityFlags {
                testable: true,
                ..Default::default()
            },
            icon: None,
            documentation_url: None,
            schema_json: serde_json::json!({
                "type": "object",
                "properties": {
                    "api_key": {
                        "type": "string",
                        "minLength": 2,
                        "x-nebula-required-mode": { "when": { "predicate": "secret-cross-field" } }
                    }
                },
                "x-nebula-root-rules": [ { "predicate": "leaked-cross-field-logic" } ],
                "additionalProperties": false
            }),
            form_json: Some(
                serde_json::json!({"version": 1, "root": {"kind": "fields", "fields": []}}),
            ),
        }
    }
}

#[tokio::test]
async fn catalog_lists_types_with_projected_schema() {
    let (state, _q) = common::create_state_with_queue().await;
    let state = state.with_credential_schema(Arc::new(OneTypePort));
    let config = ApiConfig::for_test();
    let token = create_test_jwt();
    let app = app::build_app(state, &config);

    let resp = app.oneshot(auth_get(TYPES_PATH, &token)).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "catalog must be 200 with a port"
    );
    let text = body_string(resp).await;
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    let t0 = &json["types"][0];
    assert_eq!(t0["key"], "api_key");
    assert_eq!(
        t0["schema"]["properties"]["api_key"]["minLength"], 2,
        "standard JSON-Schema keywords are kept (public contract)"
    );
    // #6: cross-field predicate logic MUST NOT leak.
    assert!(
        !text.contains("x-nebula-root-rules"),
        "public schema must strip x-nebula-root-rules; got: {text}"
    );
    assert!(
        !text.contains("leaked-cross-field-logic"),
        "root-rule predicate operands must not leak; got: {text}"
    );
    assert!(
        t0["schema"]["properties"]["api_key"]
            .get("x-nebula-required-mode")
            .is_none(),
        "predicate-bearing mode operand must be stripped; got: {text}"
    );
}

#[tokio::test]
async fn a_credential_type_serves_its_form_and_refuses_unknown_keys() {
    let config = ApiConfig::for_test();
    let token = create_test_jwt();
    for (key, expected) in [
        ("api_key", StatusCode::OK),
        ("does-not-exist", StatusCode::NOT_FOUND),
    ] {
        let (state, _q) = common::create_state_with_queue().await;
        let app = app::build_app(state.with_credential_schema(Arc::new(OneTypePort)), &config);
        let resp = app
            .oneshot(auth_get(&format!("{TYPES_PATH}/{key}/form"), &token))
            .await
            .unwrap();
        assert_eq!(resp.status(), expected, "{key}");
        if expected == StatusCode::OK {
            let json: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
            assert_eq!(json["form"]["version"], 1);
        }
    }
}

#[tokio::test]
async fn get_credential_type_404_for_unknown_with_port() {
    let (state, _q) = common::create_state_with_queue().await;
    let state = state.with_credential_schema(Arc::new(OneTypePort));
    let config = ApiConfig::for_test();
    let token = create_test_jwt();
    let app = app::build_app(state, &config);

    let resp = app
        .oneshot(auth_get(&format!("{TYPES_PATH}/does-not-exist"), &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn catalog_503_when_port_unconfigured() {
    let (state, _q) = create_state_with_queue_no_credential_port().await;
    let config = ApiConfig::for_test();
    let token = create_test_jwt();
    let app = app::build_app(state, &config);

    let resp = app.oneshot(auth_get(TYPES_PATH, &token)).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "no port ⇒ honest 503 (unchanged §4.5 stub)"
    );
}
