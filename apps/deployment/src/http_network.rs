//! Where the linked `http` plugin may connect, as the deployment says.

use std::env::VarError;

pub use nebula_plugin_http::AddressPolicy;

/// The setting [`http_addresses`] parses.
pub const HTTP_PRIVATE_NETWORK_ENV: &str = "NEBULA_HTTP_PRIVATE_NETWORK";

/// `NEBULA_HTTP_PRIVATE_NETWORK` holds something else than its two values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("NEBULA_HTTP_PRIVATE_NETWORK must be `allow` or `deny`")]
pub struct InvalidHttpPrivateNetwork;

/// Reads the value of [`HTTP_PRIVATE_NETWORK_ENV`], which the executable looks
/// up: `allow` lets an `http.api` resource connect wherever this process can,
/// `deny` or nothing to public addresses only.
///
/// # Errors
///
/// [`InvalidHttpPrivateNetwork`] for any other value, so that a typo stops the
/// process instead of picking a policy.
pub fn http_addresses(
    raw: Result<String, VarError>,
) -> Result<AddressPolicy, InvalidHttpPrivateNetwork> {
    match raw.as_deref().map(str::trim) {
        Ok("allow") => Ok(AddressPolicy::Any),
        Ok("deny") | Err(VarError::NotPresent) => Ok(AddressPolicy::PublicOnly),
        Ok(_) | Err(VarError::NotUnicode(_)) => Err(InvalidHttpPrivateNetwork),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_allow_opens_the_private_network() {
        let read = |value: &str| http_addresses(Ok(value.to_owned()));
        assert_eq!(read("allow"), Ok(AddressPolicy::Any));
        assert_eq!(read("deny"), Ok(AddressPolicy::PublicOnly));
        assert_eq!(
            http_addresses(Err(VarError::NotPresent)),
            Ok(AddressPolicy::PublicOnly)
        );
        for typo in ["", "true", "Allow"] {
            assert_eq!(read(typo), Err(InvalidHttpPrivateNetwork), "{typo:?}");
        }
    }
}
