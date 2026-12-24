//! The hosts a credential may be sent to.

use std::{
    fmt,
    net::{Ipv4Addr, Ipv6Addr},
    sync::Arc,
};

use serde::{Deserialize, Serialize};

/// Hosts a credential may be sent to, as its owner listed them.
///
/// An entry is a host (`api.example.com`, `10.0.0.5`, `[::1]`) or `*.` and a
/// domain, which stands for every host below that domain and not for the domain
/// itself. There is no port, scheme or path: whoever runs a host runs all of it.
/// Names are kept in lower case, and a name in another alphabet as `xn--`.
///
/// A credential without a list may be sent anywhere, so an empty list is none.
///
/// ```
/// use nebula_credential::AllowedHosts;
///
/// let hosts = AllowedHosts::parse(["api.example.com", "*.example.org"])?;
/// assert!(hosts.allows("API.example.com"));
/// assert!(hosts.allows("eu.files.example.org"));
/// assert!(!hosts.allows("example.org"));
/// assert!(!hosts.allows("badexample.org"));
/// # Ok::<(), nebula_credential::AllowedHostsError>(())
/// ```
///
/// `Debug` tells the number of hosts and not their names, which can say more
/// about a network than belongs in a log.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
pub struct AllowedHosts(Arc<[String]>);

/// Why a list of hosts was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AllowedHostsError {
    /// The list has no entry. To allow any host, remove the list.
    #[error("the list of hosts is empty")]
    Empty,
    /// The list has more than [`AllowedHosts::MAX_HOSTS`] entries.
    #[error("the list has more than {} hosts", AllowedHosts::MAX_HOSTS)]
    TooMany,
    /// An entry is neither a host nor `*.` and a domain.
    #[error("entry {index} is not a host such as `api.example.com` or `*.example.com`")]
    NotAHost {
        /// Position of the entry, from 0.
        index: usize,
    },
}

impl AllowedHosts {
    /// The most entries a list may have.
    pub const MAX_HOSTS: usize = 64;

    /// Reads the entries of a list. Their order does not matter, and an entry
    /// that is there twice counts once.
    ///
    /// # Errors
    ///
    /// The first thing that is wrong with the list.
    pub fn parse<I>(entries: I) -> Result<Self, AllowedHostsError>
    where
        I: IntoIterator<Item: AsRef<str>>,
    {
        let mut hosts = Vec::new();
        for (index, entry) in entries.into_iter().enumerate() {
            if index == Self::MAX_HOSTS {
                return Err(AllowedHostsError::TooMany);
            }
            hosts.push(
                normal_entry(entry.as_ref().trim()).ok_or(AllowedHostsError::NotAHost { index })?,
            );
        }
        if hosts.is_empty() {
            return Err(AllowedHostsError::Empty);
        }
        hosts.sort_unstable();
        hosts.dedup();
        Ok(Self(hosts.into()))
    }

    /// Whether the credential may be sent to `host`. Something that is not a
    /// host is not allowed.
    #[must_use]
    pub fn allows(&self, host: &str) -> bool {
        normal_host(host).is_some_and(|host| self.0.iter().any(|entry| matches(entry, &host)))
    }

    /// Whether this list allows every host that `other` allows.
    #[must_use]
    pub fn covers(&self, other: &Self) -> bool {
        other.0.iter().all(|theirs| {
            // `*.a.b` lies within `*.b` as the host `a.b` does, and within
            // itself. The host `a.b` alone does not contain it.
            self.0.iter().any(|ours| {
                ours == theirs
                    || matches(ours, theirs.strip_prefix(BELOW).unwrap_or(theirs))
                        && (ours.starts_with(BELOW) || !theirs.starts_with(BELOW))
            })
        })
    }

    /// The entries, sorted.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    /// The entries as a JSON array. No character of an entry needs an escape,
    /// see [`normal_host`].
    pub(crate) fn to_json(&self) -> String {
        format!("[\"{}\"]", self.0.join("\",\""))
    }
}

/// Opens an entry that stands for the hosts below a domain.
const BELOW: &str = "*.";

fn matches(entry: &str, host: &str) -> bool {
    match entry.strip_prefix(BELOW) {
        Some(domain) => host
            .strip_suffix(domain)
            .is_some_and(|below| below.len() > 1 && below.ends_with('.')),
        None => entry == host,
    }
}

fn normal_entry(entry: &str) -> Option<String> {
    let Some(domain) = entry.strip_prefix(BELOW) else {
        return normal_host(entry);
    };
    let domain = normal_host(domain)?;
    // Nothing is below an address.
    let address = domain.starts_with('[') || domain.parse::<Ipv4Addr>().is_ok();
    (!address).then(|| format!("{BELOW}{domain}"))
}

/// `host` as a URL would hold it: lower case, `xn--` for other alphabets, an
/// address in its usual form. A name has only letters, digits, `-`, `_` and
/// `.`, so a wildcard in the middle, a port or a path make it no host.
fn normal_host(host: &str) -> Option<String> {
    if let Ok(address) = host.parse::<Ipv6Addr>() {
        return Some(format!("[{address}]"));
    }
    match url::Host::parse(host.strip_suffix('.').unwrap_or(host)).ok()? {
        url::Host::Domain(name) => {
            let plain = name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
            let whole = name.split('.').all(|label| !label.is_empty());
            (plain && whole && name.len() <= MAX_NAME_LEN).then_some(name)
        },
        url::Host::Ipv4(address) => Some(address.to_string()),
        url::Host::Ipv6(address) => Some(format!("[{address}]")),
    }
}

/// The longest name DNS can hold, in its text form.
const MAX_NAME_LEN: usize = 253;

impl fmt::Debug for AllowedHosts {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "AllowedHosts({} hosts)", self.0.len())
    }
}

impl TryFrom<Vec<String>> for AllowedHosts {
    type Error = AllowedHostsError;

    fn try_from(entries: Vec<String>) -> Result<Self, Self::Error> {
        Self::parse(entries)
    }
}

impl From<AllowedHosts> for Vec<String> {
    fn from(hosts: AllowedHosts) -> Self {
        hosts.0.to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts<const N: usize>(entries: [&str; N]) -> AllowedHosts {
        AllowedHosts::parse(entries).expect("a list of hosts")
    }

    #[test]
    fn a_host_is_matched_as_a_whole() {
        let list = hosts(["api.example.com", "*.example.org", "10.0.0.5", "::1"]);
        for allowed in [
            "api.example.com",
            "API.Example.COM",
            "api.example.com.",
            "a.example.org",
            "a.b.example.org",
            "10.0.0.5",
            "[::1]",
            "[0:0:0:0:0:0:0:1]",
        ] {
            assert!(list.allows(allowed), "{allowed}");
        }
        for refused in [
            "",
            ".",
            "example.com",
            "www.api.example.com",
            "api.example.com.evil.test",
            "xapi.example.com",
            // The wildcard is for what is below the domain.
            "example.org",
            ".example.org",
            "evilexample.org",
            "example.org.evil.test",
            "10.0.0.50",
            "[::2]",
            // Not hosts at all.
            "api.example.com:443",
            "https://api.example.com",
            "user@api.example.com",
            "api.example.com/x",
            "*.example.org",
        ] {
            assert!(!list.allows(refused), "{refused}");
        }
    }

    #[test]
    fn an_entry_is_kept_as_a_url_would_hold_it() {
        let list = hosts([
            " Bücher.example ",
            "api.example.com.",
            "API.example.com",
            "*.Example.org",
            "127.1",
            "::0001",
        ]);
        assert_eq!(
            list.iter().collect::<Vec<_>>(),
            [
                "*.example.org",
                "127.0.0.1",
                "[::1]",
                "api.example.com",
                "xn--bcher-kva.example",
            ]
        );
        assert!(list.allows("bücher.example"));
        assert!(list.allows("xn--bcher-kva.example"));
    }

    #[test]
    fn what_is_no_host_is_refused_with_its_position() {
        for entry in [
            "",
            "*",
            "*.",
            "**.example.com",
            "*example.com",
            "api.*.com",
            "*.*.com",
            "*.10.0.0.5",
            "*.[::1]",
            "api.example.com:443",
            "https://api.example.com",
            "api.example.com/v1",
            "a..b",
            "a b",
            "a\"b",
            "a,b",
            &format!("{}.example", "a.".repeat(130)),
        ] {
            assert_eq!(
                AllowedHosts::parse(["ok.example", entry]).err(),
                Some(AllowedHostsError::NotAHost { index: 1 }),
                "{entry:?}"
            );
        }
        assert_eq!(
            AllowedHosts::parse([""; 0]).err(),
            Some(AllowedHostsError::Empty)
        );
        let many = |count: usize| (0..count).map(|n| format!("h{n}.example"));
        assert!(AllowedHosts::parse(many(AllowedHosts::MAX_HOSTS)).is_ok());
        assert_eq!(
            AllowedHosts::parse(many(AllowedHosts::MAX_HOSTS + 1)).err(),
            Some(AllowedHostsError::TooMany)
        );
    }

    #[test]
    fn a_list_covers_another_that_allows_no_more() {
        let wide = hosts(["*.example.com", "example.org"]);
        for within in [
            hosts(["*.example.com", "example.org"]),
            hosts(["example.org"]),
            hosts(["api.example.com"]),
            hosts(["*.eu.example.com", "a.b.example.com"]),
        ] {
            assert!(wide.covers(&within), "{:?}", within.0);
        }
        for beyond in [
            hosts(["example.com"]),
            hosts(["*.com"]),
            // The one host does not contain what is below it.
            hosts(["*.example.org"]),
            hosts(["example.org", "example.net"]),
            hosts(["*.badexample.com"]),
        ] {
            assert!(!wide.covers(&beyond), "{:?}", beyond.0);
        }
    }

    #[test]
    fn a_stored_list_is_checked_again_and_its_names_are_not_printed() {
        let list = hosts(["*.example.org", "api.example.com", "::1"]);
        assert_eq!(format!("{list:?}"), "AllowedHosts(3 hosts)");
        let stored = serde_json::to_string(&list).expect("names are text");
        assert_eq!(stored, list.to_json());
        assert_eq!(
            serde_json::from_str::<AllowedHosts>(&stored).ok(),
            Some(list)
        );
        for broken in ["[]", "[\"a b\"]", "null", "\"a.example\""] {
            assert!(
                serde_json::from_str::<AllowedHosts>(broken).is_err(),
                "{broken}"
            );
        }
    }
}
