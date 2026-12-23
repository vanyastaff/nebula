//! Capabilities come from the type, never from its metadata.
//!
//! [`CredentialDefinition`](nebula_credential::CredentialDefinition) once had a
//! `capabilities_enabled` field that a plugin author filled in and discovery
//! trusted. The registry now reports the operations a type implements, and no
//! metadata field can claim more. The probe reads the removed field and fails
//! with `E0609`; if the field comes back, it compiles and this test fails.

#[test]
fn compile_fail_metadata_capability_field() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/probes/metadata_capability_field.rs");
}
