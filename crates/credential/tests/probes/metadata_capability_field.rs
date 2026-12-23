//! `CredentialDefinition` has no field that claims capabilities: the registry
//! reports the operations a credential type implements.

use nebula_credential::CredentialDefinition;

fn read_capabilities_field(definition: &CredentialDefinition) {
    // E0609: the field does not exist.
    let _ = &definition.capabilities_enabled;
}

fn main() {
    let _ = read_capabilities_field;
}
