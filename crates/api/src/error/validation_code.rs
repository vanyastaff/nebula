//! What the API says about a value that a form refused.

/// The code of a refused value, with the API's own text for a person.
///
/// The set is closed. The code and the message of a validator come from a
/// component, and a message may quote what was submitted, so neither is passed
/// on. A code outside the set becomes [`INVALID_CREDENTIAL`](Self::INVALID_CREDENTIAL)
/// or [`INVALID_RESOURCE`](Self::INVALID_RESOURCE).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidationCode {
    code: &'static str,
    message: &'static str,
}

const fn known(code: &'static str, message: &'static str) -> ValidationCode {
    ValidationCode { code, message }
}

/// Each code of a rule that a form can have, and of a refused login.
const KNOWN: &[ValidationCode] = &[
    ValidationCode::REQUIRED,
    ValidationCode::INVALID_KEY,
    ValidationCode::USER_INPUT_INVALID,
    known("field.not_found", "there is no such field"),
    known("type_mismatch", "value has the wrong type"),
    known("recursion_limit", "value is nested too deeply"),
    known("value.limit_exceeded", "value is too large"),
    known("min_length", "value is too short"),
    known("max_length", "value is too long"),
    known("max_bytes", "value is too long"),
    known("min", "value is below the allowed minimum"),
    known("max", "value is above the allowed maximum"),
    known("greater_than", "value is below the allowed minimum"),
    known("less_than", "value is above the allowed maximum"),
    known("invalid_format", "value does not match the required format"),
    known("one_of", "value is not one of the allowed ones"),
    known("option.invalid", "value is not one of the allowed ones"),
    known("items.min", "the list has too few entries"),
    known("items.max", "the list has too many entries"),
    known("items.unique", "an entry of the list is there twice"),
    known("mode.required", "choose a variant"),
    known("mode.invalid", "there is no such variant"),
    known("file.max_size", "the file is too large"),
    known("file.type", "a file of this type is not accepted"),
    known("file.content", "the file cannot be read"),
    known("at_least_one", "at least one of these fields is needed"),
    known("exactly_one", "exactly one of these fields is needed"),
    known("at_most_one", "only one of these fields may have a value"),
    known("before", "the start must come before the end"),
    known("ordered", "the values are not in ascending order"),
    known(
        "secret.plain_text",
        "a secret does not belong here; choose a credential",
    ),
    known("unknown_credential_type", "no such credential type"),
    known("oauth.access_denied", "access was denied at the provider"),
    known(
        "oauth.invalid_client",
        "the client ID or the client secret is wrong",
    ),
    known(
        "oauth.invalid_endpoint",
        "an OAuth2 endpoint must be a public HTTPS address",
    ),
    known(
        "oauth.invalid_grant",
        "the login expired or was already used; start it again",
    ),
    known(
        "oauth.invalid_scopes",
        "a requested scope is not valid for this provider",
    ),
    known(
        "oauth.redirect_uri_mismatch",
        "the redirect URI is not the one registered with the provider",
    ),
    known(
        "oauth.grant_not_allowed",
        "the application may not use this kind of login",
    ),
    known(
        "oauth.callback_url_not_configured",
        "this server has no callback address for logins; its operator has to set one",
    ),
    known("oauth.refused", "the provider refused the login"),
];

impl ValidationCode {
    /// A required value is absent.
    pub const REQUIRED: Self = known("required", "value is required");
    /// An object key or a component key is malformed.
    pub const INVALID_KEY: Self = known("invalid_key", "object contains an invalid field key");
    /// Input of an interactive login cannot be decoded.
    pub const USER_INPUT_INVALID: Self = known(
        "credential.user_input_invalid",
        "interactive input is invalid",
    );
    /// A credential was refused by a rule that has no text of its own here.
    pub const INVALID_CREDENTIAL: Self = known(
        "credential.invalid",
        "credential data failed schema validation",
    );
    /// A resource was refused by a rule that has no text of its own here.
    pub const INVALID_RESOURCE: Self = known(
        "resource.invalid",
        "resource configuration failed schema validation",
    );

    /// The code of the closed set with this name, if there is one.
    #[must_use]
    pub fn find(code: &str) -> Option<Self> {
        KNOWN.iter().copied().find(|known| known.code == code)
    }

    /// Stable machine-readable code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.code
    }

    /// Text for a person, without anything that was submitted.
    #[must_use]
    pub const fn message(self) -> &'static str {
        self.message
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_named_once_and_an_unknown_one_is_not_retained() {
        for (index, known) in KNOWN.iter().enumerate() {
            assert_eq!(ValidationCode::find(known.code), Some(*known));
            assert!(!known.message.is_empty());
            assert!(
                KNOWN[..index].iter().all(|other| other.code != known.code),
                "{}",
                known.code
            );
        }
        assert_eq!(ValidationCode::find("submitted-secret-in-a-code"), None);
    }

    /// The codes of `nebula_credential`'s OAuth2 login. One that is missing here
    /// reaches the user as "credential data failed schema validation".
    #[test]
    fn a_refused_login_keeps_its_reason() {
        for code in [
            "oauth.access_denied",
            "oauth.callback_url_not_configured",
            "oauth.grant_not_allowed",
            "oauth.invalid_client",
            "oauth.invalid_endpoint",
            "oauth.invalid_grant",
            "oauth.invalid_scopes",
            "oauth.redirect_uri_mismatch",
            "oauth.refused",
        ] {
            assert!(ValidationCode::find(code).is_some(), "{code}");
        }
    }
}
