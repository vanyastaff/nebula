//! Where the resources of the linked plugins may connect, as the deployment
//! says.

use std::env::VarError;

pub use nebula_plugin_http::AddressPolicy;

/// The setting for `http.api` resources.
pub const HTTP_PRIVATE_NETWORK_ENV: &str = "NEBULA_HTTP_PRIVATE_NETWORK";

/// The setting for `postgres.database` resources.
pub const POSTGRES_PRIVATE_NETWORK_ENV: &str = "NEBULA_POSTGRES_PRIVATE_NETWORK";

/// Where the resources of each kind may connect; public addresses only by
/// default.
///
/// The two are apart because they open different things: a database speaks its
/// own protocol, while HTTP reaches every internal service and the metadata
/// endpoint of a cloud.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceAddresses {
    /// For `http.api`.
    pub http: AddressPolicy,
    /// For `postgres.database`.
    pub postgres: AddressPolicy,
}

impl Default for ResourceAddresses {
    fn default() -> Self {
        Self {
            http: AddressPolicy::PublicOnly,
            postgres: AddressPolicy::PublicOnly,
        }
    }
}

/// A setting holds something else than its two values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{variable} must be `allow` or `deny`")]
pub struct InvalidPrivateNetwork {
    variable: &'static str,
}

impl ResourceAddresses {
    /// Reads the settings through `variable`, which the executable gives:
    /// `allow` lets a resource connect wherever this process can, `deny` or
    /// nothing to public addresses only.
    ///
    /// # Errors
    ///
    /// [`InvalidPrivateNetwork`] for any other value, so that a typo stops the
    /// process instead of picking a policy.
    pub fn read(
        variable: impl Fn(&'static str) -> Result<String, VarError>,
    ) -> Result<Self, InvalidPrivateNetwork> {
        let policy = |name| match variable(name).as_deref().map(str::trim) {
            Ok("allow") => Ok(AddressPolicy::Any),
            Ok("deny") | Err(VarError::NotPresent) => Ok(AddressPolicy::PublicOnly),
            Ok(_) | Err(VarError::NotUnicode(_)) => Err(InvalidPrivateNetwork { variable: name }),
        };
        Ok(Self {
            http: policy(HTTP_PRIVATE_NETWORK_ENV)?,
            postgres: policy(POSTGRES_PRIVATE_NETWORK_ENV)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_allow_opens_the_private_network() {
        let read = |set: &'static str, value: &'static str| {
            ResourceAddresses::read(move |name| {
                if name == set {
                    Ok(value.to_owned())
                } else {
                    Err(VarError::NotPresent)
                }
            })
        };
        let closed = ResourceAddresses::default();
        assert_eq!(
            read(HTTP_PRIVATE_NETWORK_ENV, "allow"),
            Ok(ResourceAddresses {
                http: AddressPolicy::Any,
                ..closed
            })
        );
        assert_eq!(
            read(POSTGRES_PRIVATE_NETWORK_ENV, "allow"),
            Ok(ResourceAddresses {
                postgres: AddressPolicy::Any,
                ..closed
            })
        );
        for variable in [HTTP_PRIVATE_NETWORK_ENV, POSTGRES_PRIVATE_NETWORK_ENV] {
            assert_eq!(read(variable, "deny"), Ok(closed));
            for typo in ["", "true", "Allow"] {
                let refused = read(variable, typo).expect_err(typo);
                assert!(refused.to_string().contains(variable), "{refused}");
            }
        }
        assert_eq!(read("", ""), Ok(closed), "nothing is set");
    }
}
