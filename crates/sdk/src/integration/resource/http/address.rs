//! Which addresses a transport may connect to.

use std::{fmt, net::IpAddr};

use nebula_credential::runtime::{
    OAUTH_DNS_MAX_ANSWERS, oauth_egress_ip_is_globally_routable, validate_oauth_dns_answers,
};
use reqwest::{
    Url,
    dns::{Addrs, Name, Resolve, Resolving},
};

/// Which addresses an [`HttpTransport`](super::HttpTransport) may connect to
/// ([`HttpTransport::with_address_policy`](super::HttpTransport::with_address_policy)).
///
/// The base URL of a stored resource is written by a workspace user, and the
/// request leaves from the machine that runs the workflow. That machine
/// reaches services the user does not: a database on `10.0.0.5`, the metadata
/// endpoint of its cloud on `169.254.169.254`. A deployment that does not
/// trust its users with those takes [`PublicOnly`](Self::PublicOnly).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum AddressPolicy {
    /// Every address: for a base URL the deployment's own operator writes.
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

impl AddressPolicy {
    /// Whether a transport under this policy may connect to `address`.
    #[must_use]
    pub fn allows(self, address: IpAddr) -> bool {
        match self {
            Self::Any => true,
            Self::PublicOnly => oauth_egress_ip_is_globally_routable(address),
        }
    }
}

/// The address `url` names literally, if its host is one. The client connects
/// to such a host without asking a resolver.
pub(super) fn literal_address(url: &Url) -> Option<IpAddr> {
    url.host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .ok()
}

/// No address of the host may be connected to.
#[derive(Debug)]
struct AddressRefused;

impl fmt::Display for AddressRefused {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the host is not on the public internet")
    }
}

impl std::error::Error for AddressRefused {}

/// Whether the request failed because the resolver refused the host's
/// addresses.
pub(super) fn is_refused(error: &reqwest::Error) -> bool {
    std::iter::successors(std::error::Error::source(error), |error| error.source())
        .any(<dyn std::error::Error>::is::<AddressRefused>)
}

/// The system's resolver under [`AddressPolicy::PublicOnly`]. The connector
/// dials the addresses it is handed and resolves nothing a second time.
pub(super) struct PublicResolver;

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let answers: Vec<IpAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                // One over the limit, so that an oversized answer is refused
                // and not cut short.
                .take(OAUTH_DNS_MAX_ANSWERS.saturating_add(1))
                .map(|answer| answer.ip())
                .collect();
            let addresses = validate_oauth_dns_answers(answers).map_err(|_| AddressRefused)?;
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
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
    fn public_only_refuses_the_deployments_own_network(
        #[case] address: &str,
        #[case] public: bool,
    ) {
        let address = address.parse().expect("an address");
        assert_eq!(AddressPolicy::PublicOnly.allows(address), public);
        assert!(AddressPolicy::Any.allows(address));
    }

    #[rstest]
    #[case::name("https://api.example.com", None)]
    #[case::v4("https://10.0.0.5:8443/v1", Some("10.0.0.5"))]
    #[case::v6("https://[fd00::1]/v1", Some("fd00::1"))]
    // Other spellings of an IPv4 address, which the URL parser normalizes.
    #[case::decimal("https://2130706433", Some("127.0.0.1"))]
    #[case::hexadecimal("https://0x7f.1", Some("127.0.0.1"))]
    fn a_literal_address_is_read_from_the_host(#[case] url: &str, #[case] address: Option<&str>) {
        assert_eq!(
            literal_address(&Url::parse(url).expect("a url")),
            address.map(|address| address.parse().expect("an address"))
        );
    }

    #[tokio::test]
    async fn a_name_that_resolves_to_this_machine_is_refused() {
        let Err(error) = PublicResolver
            .resolve("localhost".parse().expect("a name"))
            .await
        else {
            panic!("localhost is refused");
        };
        assert!(error.is::<AddressRefused>(), "{error:?}");
    }
}
