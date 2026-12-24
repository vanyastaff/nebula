//! Which addresses a resource may connect to.

use std::{
    io,
    net::{IpAddr, SocketAddr},
};

use nebula_credential::runtime::{
    OAUTH_DNS_MAX_ANSWERS, oauth_egress_ip_is_globally_routable, validate_oauth_dns_answers,
};

/// Which addresses a resource may connect to.
///
/// The host of a stored resource is written by a workspace user, and the
/// connection leaves from the machine that runs the workflow. That machine
/// reaches services the user does not: a database on `10.0.0.5`, the metadata
/// endpoint of its cloud on `169.254.169.254`. A deployment that does not
/// trust its users with those takes [`PublicOnly`](Self::PublicOnly).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum AddressPolicy {
    /// Every address: for a host the deployment's own operator writes.
    #[default]
    Any,
    /// Globally routable addresses only: no loopback, private, link-local,
    /// shared, documentation, multicast or reserved address, and no IPv6
    /// address that stands for an IPv4 one.
    ///
    /// A host name is checked on every address it resolves to, at each
    /// connection, and the connection uses those same addresses. So a name
    /// that is pointed elsewhere later gains nothing.
    PublicOnly,
}

/// A host has no address to connect to.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AddressError {
    /// The name has no address, or the resolver did not answer.
    #[error("the host name does not resolve")]
    Unresolved(#[source] io::Error),
    /// The policy does not allow an address of the host.
    #[error("the host is not on the public internet")]
    Refused,
}

impl AddressPolicy {
    /// Whether a resource under this policy may connect to `address`.
    #[must_use]
    pub fn allows(self, address: IpAddr) -> bool {
        match self {
            Self::Any => true,
            Self::PublicOnly => oauth_egress_ip_is_globally_routable(address),
        }
    }
}

/// The addresses of `host`, a name or an address, from the system's
/// resolver: at least one, all allowed by `policy`.
///
/// Connect to one of these and resolve nothing a second time, or the
/// check is about another address than the connection.
///
/// # Errors
///
/// [`AddressError::Refused`] when one of the addresses is not allowed, or
/// a public host has more of them than anybody needs;
/// [`AddressError::Unresolved`] when there is none.
pub async fn resolve_host(host: &str, policy: AddressPolicy) -> Result<Vec<IpAddr>, AddressError> {
    let answers: Vec<IpAddr> = tokio::net::lookup_host((host, 0))
        .await
        .map_err(AddressError::Unresolved)?
        // One over the limit, so that an oversized answer is refused and
        // not cut short.
        .take(OAUTH_DNS_MAX_ANSWERS.saturating_add(1))
        .map(|answer| answer.ip())
        .collect();
    if answers.is_empty() {
        return Err(AddressError::Unresolved(io::ErrorKind::NotFound.into()));
    }
    match policy {
        AddressPolicy::Any => Ok(answers),
        AddressPolicy::PublicOnly => validate_oauth_dns_answers(answers)
            .map(|allowed| allowed.iter().map(SocketAddr::ip).collect())
            .map_err(|_| AddressError::Refused),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::private("10.0.0.5", false)]
    #[case::loopback("127.0.0.1", false)]
    #[case::cloud_metadata("169.254.169.254", false)]
    #[case::shared("100.64.0.1", false)]
    #[case::v6_loopback("::1", false)]
    #[case::v6_unique_local("fd00:ec2::254", false)]
    #[case::mapped("::ffff:10.0.0.5", false)]
    #[case::public("1.1.1.1", true)]
    #[case::v6_public("2606:4700:4700::1111", true)]
    #[tokio::test]
    async fn public_only_refuses_the_deployments_own_network(
        #[case] host: &str,
        #[case] public: bool,
    ) {
        let address = host.parse().expect("an address");
        assert_eq!(AddressPolicy::PublicOnly.allows(address), public);
        assert!(AddressPolicy::Any.allows(address));

        match resolve_host(host, AddressPolicy::PublicOnly).await {
            Ok(addresses) => assert_eq!((addresses, public), (vec![address], true)),
            Err(error) => {
                std::assert_matches!(error, AddressError::Refused);
                assert!(!public);
            },
        }
        let any = resolve_host(host, AddressPolicy::Any)
            .await
            .expect("resolves");
        assert_eq!(any, [address]);
    }

    #[tokio::test]
    async fn a_name_that_resolves_to_this_machine_is_refused() {
        let refused = resolve_host("localhost", AddressPolicy::PublicOnly).await;
        std::assert_matches!(refused, Err(AddressError::Refused));
        let any = resolve_host("localhost", AddressPolicy::Any).await;
        assert!(any.expect("resolves").iter().all(IpAddr::is_loopback));
    }
}
