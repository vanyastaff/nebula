//! Architecture ratchet for type-directed credential refresh.
//!
//! Refresh dispatch must remain generic over `Refreshable`: credential keys
//! are registry identity, not a runtime type discriminator, and generic state
//! must never be reinterpreted through a cleartext `serde_json::Value`.

/// The one refresh path: the service section that owns the claim, and the
/// erased operation it calls.
const REFRESH_PATH: [(&str, &str); 2] = [
    (
        "service/capabilities.rs",
        include_str!("../src/service/capabilities.rs"),
    ),
    ("service/ops.rs", include_str!("../src/service/ops.rs")),
];

#[test]
fn refresh_path_has_no_concrete_type_or_value_round_trip() {
    for (file, source) in REFRESH_PATH {
        for (needle, why) in [
            (
                "OAuth2Credential",
                "must not name a concrete credential implementation",
            ),
            (
                "OAuth2State",
                "must not reinterpret state as a concrete credential state",
            ),
            (
                "serde_json::to_value",
                "must not create a cleartext Value round-trip",
            ),
            (
                "serde_json::from_value",
                "must not decode a cleartext Value round-trip",
            ),
            (
                "timeout(",
                "must not cancel the owned provider/persistence critical section",
            ),
        ] {
            assert!(!source.contains(needle), "{file} {why}");
        }
    }
}

#[test]
fn refresh_section_does_not_route_by_credential_key() {
    let (file, source) = REFRESH_PATH[0];
    assert!(
        !source.contains("C::KEY"),
        "{file} must dispatch through the registered operation, not C::KEY"
    );
}

#[test]
fn refresh_transport_is_not_a_public_context_capability() {
    let source = include_str!("../src/context.rs");

    assert!(
        !source.contains("pub fn refresh_transport("),
        "CredentialContext must not expose the runtime transport publicly"
    );
    assert!(
        !source.contains("pub fn for_refresh_critical_section("),
        "public callers must not be able to stamp a runtime transport"
    );
    assert!(
        !source.contains("pub fn refresh_transport(mut self"),
        "CredentialContextBuilder must not gain a public transport method"
    );
}
