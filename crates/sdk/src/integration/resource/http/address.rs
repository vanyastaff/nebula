//! Which addresses a transport may connect to.

use std::net::{IpAddr, SocketAddr};

use nebula_resource::{AddressError, AddressPolicy};
use reqwest::{
    Url,
    dns::{Addrs, Name, Resolve, Resolving},
};

/// The address `url` names literally, if its host is one. The client connects
/// to such a host without asking a resolver.
pub(super) fn literal_address(url: &Url) -> Option<IpAddr> {
    url.host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .ok()
}

/// Whether the request failed because the resolver refused the host's
/// addresses.
pub(super) fn is_refused(error: &reqwest::Error) -> bool {
    std::iter::successors(std::error::Error::source(error), |error| error.source())
        .any(|error| matches!(error.downcast_ref(), Some(AddressError::Refused)))
}

/// The system's resolver under [`AddressPolicy::PublicOnly`]. The connector
/// dials the addresses it is handed and resolves nothing a second time.
pub(super) struct PublicResolver;

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addresses =
                nebula_resource::resolve_host(name.as_str(), AddressPolicy::PublicOnly).await?;
            let addresses = addresses.into_iter().map(|ip| SocketAddr::new(ip, 0));
            Ok(Box::new(addresses) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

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
        std::assert_matches!(error.downcast_ref(), Some(AddressError::Refused));
    }
}
