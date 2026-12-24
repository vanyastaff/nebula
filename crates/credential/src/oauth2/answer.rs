//! Reading of token-endpoint answers.
//!
//! The answer decides whether a request may ever be sent again, so it has three
//! outcomes and not two: tokens were issued, the provider refused and issued
//! nothing, or the answer says neither.
//!
//! Provider text never leaves this module (SEC-02): error codes are matched
//! against a fixed table and descriptions are not read at all.

use std::{collections::HashSet, fmt};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, de::IgnoredAny};
use serde_json::{Map, Value};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::request::{is_scope, is_token};
use crate::{AccountName, SecretString, runtime::OAuthResponse};

/// Bound on the scopes kept from one answer. They are informational, so the
/// bound is on size alone: Microsoft and Slack report far more than were asked.
const MAX_GRANTED_SCOPE_BYTES: usize = 16 * 1024;

/// What one complete answer of a token endpoint says.
#[derive(Debug)]
#[must_use = "the answer decides whether the request may be sent again"]
pub(crate) enum TokenAnswer {
    /// Tokens were issued.
    Issued(IssuedTokens),
    /// The provider refused the request, so nothing was issued.
    Refused(Refusal),
    /// The answer proves neither, so what the provider did is not known.
    Unclear(UnclearAnswer),
}

/// The tokens of one answer, checked as a whole before any of them is used.
pub(crate) struct IssuedTokens {
    pub(crate) access_token: SecretString,
    /// Absent when the provider keeps the previous one valid.
    pub(crate) refresh_token: Option<SecretString>,
    /// Absent when the provider does not say.
    pub(crate) expires_at: Option<DateTime<Utc>>,
    /// Absent when the provider reports none, which means "as requested".
    pub(crate) scopes: Option<Vec<String>>,
    /// Whose tokens they are, if the answer has an ID token.
    pub(crate) account: Option<AccountName>,
}

impl fmt::Debug for IssuedTokens {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("IssuedTokens(<redacted>)")
    }
}

/// An answer that is neither a token nor a known refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UnclearAnswer {
    /// HTTP status of the answer.
    pub(crate) status: u16,
    /// What is wrong with it, for the log.
    pub(crate) problem: &'static str,
}

/// Why a provider refused a token request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The user, or a policy of the provider, denied the access.
    AccessDenied,
    /// The client ID or the client secret is wrong.
    InvalidClient,
    /// The code or the refresh token is expired, revoked or already used, or the
    /// user has to agree again.
    InvalidGrant,
    /// The request lacks something this provider needs.
    InvalidRequest,
    /// A scope is unknown or not allowed.
    InvalidScope,
    /// The redirect URI is not the one registered with the provider.
    RedirectUriMismatch,
    /// The application may not use this grant.
    UnauthorizedClient,
    /// The provider does not know this grant.
    UnsupportedGrantType,
    /// The provider cannot answer now, or got too many requests.
    TemporarilyUnavailable,
    /// The provider gave a reason this module does not know.
    UnknownReason,
    /// The request was refused without a reason, as a gateway or a wrong address
    /// does it.
    NoReason,
}

impl Refusal {
    /// The refusal behind an `error` value: the codes of RFC 6749, and the ones
    /// GitHub, Slack and Microsoft use in their place.
    pub(crate) fn from_code(code: &str) -> Self {
        match code {
            "access_denied" => Self::AccessDenied,
            "invalid_client"
            | "incorrect_client_credentials" // GitHub
            | "invalid_client_id" // Slack
            | "bad_client_secret" => Self::InvalidClient, // Slack
            "invalid_grant"
            | "bad_verification_code" // GitHub
            | "bad_refresh_token" // GitHub
            | "invalid_code" // Slack
            | "code_expired" // Slack
            | "invalid_refresh_token" // Slack
            | "interaction_required" // Microsoft
            | "consent_required" => Self::InvalidGrant, // Microsoft
            "invalid_request" => Self::InvalidRequest,
            "invalid_scope" => Self::InvalidScope,
            "redirect_uri_mismatch" // GitHub, Google
            | "bad_redirect_uri" => Self::RedirectUriMismatch, // Slack
            "unauthorized_client" => Self::UnauthorizedClient,
            "unsupported_grant_type" => Self::UnsupportedGrantType,
            "temporarily_unavailable" | "server_error" => Self::TemporarilyUnavailable,
            _ => Self::UnknownReason,
        }
    }

    /// Fixed code for diagnostics.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::AccessDenied => "access_denied",
            Self::InvalidClient => "invalid_client",
            Self::InvalidGrant => "invalid_grant",
            Self::InvalidRequest => "invalid_request",
            Self::InvalidScope => "invalid_scope",
            Self::RedirectUriMismatch => "redirect_uri_mismatch",
            Self::UnauthorizedClient => "unauthorized_client",
            Self::UnsupportedGrantType => "unsupported_grant_type",
            Self::TemporarilyUnavailable => "temporarily_unavailable",
            Self::UnknownReason => "unknown_reason",
            Self::NoReason => "no_reason",
        }
    }
}

/// Read one complete token-endpoint answer. `now` is when it arrived.
pub(crate) fn read_token_answer(response: &OAuthResponse, now: DateTime<Utc>) -> TokenAnswer {
    let status = response.status();
    let unclear = |problem| TokenAnswer::Unclear(UnclearAnswer { status, problem });
    let body = serde_json::from_slice::<AnswerBody>(response.body().as_ref());
    match status {
        200..300 => {
            let Ok(body) = body else {
                return unclear("the body is not a token answer");
            };
            let Some(code) = &body.error else {
                return match body.into_tokens(now) {
                    Ok(tokens) => TokenAnswer::Issued(tokens),
                    Err(problem) => unclear(problem),
                };
            };
            // GitHub and Slack refuse with 200. Only a reason that is known to
            // refuse counts here: the status itself says that all went well.
            match Refusal::from_code(code.expose_secret()) {
                _ if body.access_token.is_some() => unclear("an error and a token in one answer"),
                Refusal::UnknownReason | Refusal::TemporarilyUnavailable => {
                    unclear("a success with an error that is not a known refusal")
                },
                refusal => TokenAnswer::Refused(refusal),
            }
        },
        // RFC 9110 §15.5: the request was not fulfilled. Whatever the body says,
        // it can only add the reason.
        400..500 => match body {
            Ok(body) if body.access_token.is_some() => unclear("a refusal with a token"),
            // Too early or too many requests, or one that did not arrive in time.
            _ if matches!(status, 408 | 425 | 429) => {
                TokenAnswer::Refused(Refusal::TemporarilyUnavailable)
            },
            Ok(AnswerBody {
                error: Some(ref code),
                ..
            }) => TokenAnswer::Refused(Refusal::from_code(code.expose_secret())),
            _ => TokenAnswer::Refused(Refusal::NoReason),
        },
        // The provider may have issued tokens before it failed.
        _ => unclear("the status is neither a success nor a refusal"),
    }
}

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct AnswerBody {
    access_token: Option<SecretString>,
    token_type: Option<SecretString>,
    refresh_token: Option<SecretString>,
    #[zeroize(skip)]
    expires_in: Option<Lifetime>,
    #[zeroize(skip)]
    scope: Option<GrantedScopes>,
    /// Added by OpenID Connect for the scope `openid`. It serves only to name
    /// the account, so nothing in it makes the answer unusable.
    #[serde(default, deserialize_with = "text_or_nothing")]
    id_token: Option<SecretString>,
    error: Option<SecretString>,
}

/// A text, or nothing in place of any other value.
fn text_or_nothing<'de, D>(deserializer: D) -> Result<Option<SecretString>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Field {
        Text(SecretString),
        Other(IgnoredAny),
    }
    Ok(match Field::deserialize(deserializer)? {
        Field::Text(text) => Some(text),
        Field::Other(_) => None,
    })
}

/// The name in an ID token.
///
/// The signature is not checked. OpenID Connect Core 3.1.3.7 allows that for a
/// token that came from the token endpoint itself, and the name decides nothing.
fn account_of(id_token: &SecretString) -> Option<AccountName> {
    let claims = id_token.expose_secret().split('.').nth(1)?;
    let claims = Zeroizing::new(URL_SAFE_NO_PAD.decode(claims).ok()?);
    let claims: Map<String, Value> = serde_json::from_slice(&claims).ok()?;
    // Microsoft keeps `preferred_username` for showing it to people; Google has
    // only the address.
    ["preferred_username", "email", "name"]
        .iter()
        .filter_map(|claim| claims.get(*claim)?.as_str())
        .find_map(AccountName::new)
}

/// Seconds, as a number or, from some providers, as text.
#[derive(Deserialize)]
#[serde(untagged)]
enum Lifetime {
    Number(u64),
    Text(String),
}

/// One string, or a list as Twitch sends it.
#[derive(Deserialize)]
#[serde(untagged)]
enum GrantedScopes {
    Joined(String),
    List(Vec<String>),
}

impl AnswerBody {
    fn into_tokens(mut self, now: DateTime<Utc>) -> Result<IssuedTokens, &'static str> {
        let access_token = self
            .access_token
            .take()
            .filter(|token| is_token(token.expose_secret()))
            .ok_or("no usable access token")?;
        if self
            .token_type
            .as_ref()
            .is_some_and(|kind| !is_bearer(kind.expose_secret()))
        {
            return Err("the token is not a bearer token");
        }
        let refresh_token = self.refresh_token.take();
        if refresh_token
            .as_ref()
            .is_some_and(|token| !is_token(token.expose_secret()))
        {
            return Err("the refresh token is unusable");
        }
        let expires_at = self
            .expires_in
            .take()
            .map(|lifetime| lifetime.end(now).ok_or("the lifetime is unusable"))
            .transpose()?;
        let scopes = self
            .scope
            .take()
            .map(|scopes| scopes.read().ok_or("the granted scopes are unusable"))
            .transpose()?;
        Ok(IssuedTokens {
            access_token,
            refresh_token,
            expires_at,
            scopes,
            account: self.id_token.as_ref().and_then(account_of),
        })
    }
}

/// Whether a token of this type goes into `Authorization: Bearer`.
///
/// RFC 6749 §7.1 forbids to use a type that is not understood, so the list is
/// closed. Slack names its bearer tokens after who holds them.
fn is_bearer(token_type: &str) -> bool {
    ["bearer", "bot", "user"]
        .iter()
        .any(|known| token_type.eq_ignore_ascii_case(known))
}

impl Lifetime {
    fn end(self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let seconds = match self {
            Self::Number(seconds) => seconds,
            Self::Text(text) => text.parse().ok()?,
        };
        let lifetime = chrono::Duration::try_seconds(i64::try_from(seconds).ok()?)?;
        now.checked_add_signed(lifetime)
    }
}

impl GrantedScopes {
    /// The granted scopes, each once, in the order of the answer.
    ///
    /// They may differ from the requested ones: Google answers `email` with a
    /// URL, Microsoft adds scopes, a user may untick some. GitHub joins them
    /// with commas and answers an empty string for an application without any.
    fn read(self) -> Option<Vec<String>> {
        let reported = match self {
            Self::Joined(joined) => vec![joined],
            Self::List(list) => list,
        };
        if reported.iter().map(String::len).sum::<usize>() > MAX_GRANTED_SCOPE_BYTES {
            return None;
        }
        let mut seen = HashSet::new();
        reported
            .iter()
            .flat_map(|part| part.split([' ', ',']))
            .filter(|scope| !scope.is_empty() && seen.insert(*scope))
            .map(|scope| is_scope(scope).then(|| scope.to_owned()))
            .collect()
    }
}

#[cfg(test)]
#[path = "answer_tests.rs"]
mod tests;
