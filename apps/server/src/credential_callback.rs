//! Where a login of a credential comes back to in the browser.
//!
//! The server mounts no page of its own for it: the address belongs to the
//! client application of the deployment, which hands the callback to
//! `resolve/continue`. The same address is registered with every service.

use std::env::VarError;

use url::{Host, Url};

/// The environment variable with the address.
pub(crate) const CALLBACK_URL_VAR: &str = "NEBULA_CRED_CALLBACK_URL";

const MAX_BYTES: usize = 2048;

/// `NEBULA_CRED_CALLBACK_URL` is not an address a browser can come back to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "{CALLBACK_URL_VAR} must be an absolute https address, or http on this computer, \
     without a user name and a fragment"
)]
pub(crate) struct InvalidCallbackUrl;

/// Read the address from the value of [`CALLBACK_URL_VAR`]; `None` when it is
/// not set.
///
/// The text stays as it was written: a service compares it with the registered
/// address character by character.
pub(crate) fn callback_url(
    raw: Result<String, VarError>,
) -> Result<Option<String>, InvalidCallbackUrl> {
    let raw = match raw {
        Ok(raw) => raw,
        Err(VarError::NotPresent) => return Ok(None),
        Err(VarError::NotUnicode(_)) => return Err(InvalidCallbackUrl),
    };
    let url = Url::parse(&raw).map_err(|_| InvalidCallbackUrl)?;
    let on_this_computer = match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => return Err(InvalidCallbackUrl),
    };
    let usable = raw.len() <= MAX_BYTES
        && raw.bytes().all(|byte| byte.is_ascii_graphic())
        && (url.scheme() == "https" || (url.scheme() == "http" && on_this_computer))
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none();
    if usable {
        Ok(Some(raw))
    } else {
        Err(InvalidCallbackUrl)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_stays_as_it_was_written() {
        for address in [
            "https://nebula.example",
            "https://nebula.example/credentials/callback",
            "https://nebula.example/callback?tenant=a",
            "http://localhost:3000/callback",
            "http://127.0.0.1:3000/callback",
            "http://[::1]:3000/callback",
        ] {
            assert_eq!(
                callback_url(Ok(address.to_owned())),
                Ok(Some(address.to_owned()))
            );
        }
        assert_eq!(callback_url(Err(VarError::NotPresent)), Ok(None));
    }

    #[test]
    fn an_address_no_service_would_take_stops_the_server() {
        let long = format!("https://nebula.example/{}", "a".repeat(MAX_BYTES));
        for address in [
            "",
            "/callback",
            "nebula.example/callback",
            "http://nebula.example/callback",
            "http://localhost.example/callback",
            "ftp://nebula.example/callback",
            "javascript:alert(1)",
            "https://user@nebula.example/callback",
            "https://nebula.example/callback#done",
            "https://nebula.example/call back",
            " https://nebula.example/callback",
            &long,
        ] {
            assert_eq!(
                callback_url(Ok(address.to_owned())),
                Err(InvalidCallbackUrl),
                "{address:?}"
            );
        }
    }
}
