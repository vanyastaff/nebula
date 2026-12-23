//! The name of the account behind a credential.

use std::fmt;

use serde::{Deserialize, Serialize};

/// What a service calls the account a credential signs in as: a login, an email
/// address, a workspace.
///
/// It is there for people, who tell two credentials of one service apart by it.
/// The service may change it at any time, so nothing is ever decided by it.
///
/// `Debug` shows no name: it is personal data.
///
/// ```
/// use nebula_credential::AccountName;
///
/// let account = AccountName::new(" octocat ").expect("a usable name");
/// assert_eq!(account.as_str(), "octocat");
/// assert!(AccountName::new("").is_none());
/// ```
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AccountName(String);

impl AccountName {
    /// The longest name, in characters. It fits any email address.
    pub const MAX_CHARS: usize = 320;

    /// The name without the spaces around it, or nothing when it cannot be
    /// shown: it is empty, too long, or has characters that change how the text
    /// around it is displayed.
    #[must_use]
    pub fn new(name: &str) -> Option<Self> {
        let name = name.trim();
        let shows = !name.is_empty()
            && name.chars().take(Self::MAX_CHARS + 1).count() <= Self::MAX_CHARS
            && !name.chars().any(rewrites_display);
        shows.then(|| Self(name.to_owned()))
    }

    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Control characters, and the ones that turn the direction of a text.
fn rewrites_display(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

impl fmt::Debug for AccountName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AccountName(<redacted>)")
    }
}

impl From<AccountName> for String {
    fn from(account: AccountName) -> Self {
        account.0
    }
}

impl TryFrom<String> for AccountName {
    type Error = &'static str;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::new(&name).ok_or("the account name cannot be shown")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_cannot_be_shown_is_none() {
        let longest = "ж".repeat(AccountName::MAX_CHARS);
        assert_eq!(
            AccountName::new(&longest).as_ref().map(AccountName::as_str),
            Some(longest.as_str())
        );
        for unusable in [
            "",
            "  \n",
            "two\nlines",
            "a\u{0}b",
            "user\u{202e}moc.elpmaxe",
            &format!("{longest}ж"),
        ] {
            assert!(AccountName::new(unusable).is_none(), "{unusable:?}");
        }
    }

    #[test]
    fn a_stored_name_is_checked_again_and_never_printed() {
        let account = AccountName::new("octocat").expect("a usable name");
        assert_eq!(format!("{account:?}"), "AccountName(<redacted>)");
        let stored = serde_json::to_value(&account).expect("a name is text");
        assert_eq!(stored, serde_json::json!("octocat"));
        assert_eq!(
            serde_json::from_value::<AccountName>(stored).ok(),
            Some(account)
        );
        assert!(serde_json::from_value::<AccountName>(serde_json::json!("a\nb")).is_err());
    }
}
