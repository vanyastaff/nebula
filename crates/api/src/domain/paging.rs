//! Keyset paging of lists that are ordered by time: the opaque cursor token,
//! the page size, and how both are refused.
//!
//! The token is base64url (no padding) of a versioned JSON object, per the
//! API-wide cursor rule (spec §05). It carries no tenant: the scope comes from
//! the request, so a token replayed in another tenant can only page that
//! tenant's own list.

use std::{fmt::Display, str::FromStr};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::SecondsFormat;
use nebula_storage_port::MicrosInstant;
use serde::{Deserialize, Serialize};

use crate::error::{ApiError, ValidationFieldError};

/// The place after one item of a list: its instant, and its id for the items of
/// the same instant.
///
/// Parsed with [`FromStr`]; produced by [`Cursor::encode`]. Any token that the
/// list did not issue (wrong version, unknown field, an id of another kind,
/// oversized) is rejected with one fixed problem that never echoes the token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cursor<I> {
    pub(crate) at: MicrosInstant,
    pub(crate) id: I,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CursorPayload {
    v: u8,
    /// Microseconds since the epoch.
    t: i64,
    id: String,
}

/// Version tag of the payload; any other version is rejected, so the encoding
/// can change without misreading old tokens.
const CURSOR_VERSION: u8 = 1;

/// Upper bound on a token: a prefixed ULID and a timestamp fit comfortably;
/// anything longer was not issued here.
const MAX_CURSOR_LEN: usize = 256;

impl<I: Display> Cursor<I> {
    /// # Errors
    ///
    /// [`ApiError::Internal`] if the cursor cannot be written, which its shape
    /// rules out.
    pub(crate) fn encode(&self) -> Result<String, ApiError> {
        let payload = CursorPayload {
            v: CURSOR_VERSION,
            t: self.at.as_micros(),
            id: self.id.to_string(),
        };
        let json = serde_json::to_vec(&payload)
            .map_err(|_| ApiError::Internal("list cursor did not encode".into()))?;
        Ok(URL_SAFE_NO_PAD.encode(json))
    }
}

impl<I: FromStr> FromStr for Cursor<I> {
    type Err = ApiError;

    fn from_str(token: &str) -> Result<Self, Self::Err> {
        let reject = || {
            invalid(
                "invalid_cursor",
                "cursor was not issued by this endpoint",
                "next_cursor from a previous page",
                "<opaque>",
            )
        };
        if token.len() > MAX_CURSOR_LEN {
            return Err(reject());
        }
        let bytes = URL_SAFE_NO_PAD.decode(token).map_err(|_| reject())?;
        let payload: CursorPayload = serde_json::from_slice(&bytes).map_err(|_| reject())?;
        if payload.v != CURSOR_VERSION {
            return Err(reject());
        }
        Ok(Self {
            at: MicrosInstant::from_micros(payload.t).ok_or_else(reject)?,
            id: payload.id.parse().map_err(|_| reject())?,
        })
    }
}

/// The page size for a `limit`: the default of the list without one, at most
/// 100, and never 0.
///
/// `new` makes the page size of the store, whose own bounds are 1 to 100.
///
/// # Errors
///
/// [`ApiError::Validation`] for 0.
pub(crate) fn page_size<S: Default, E>(
    limit: Option<u32>,
    new: impl FnOnce(u8) -> Result<S, E>,
) -> Result<S, ApiError> {
    const MAX: u8 = 100;
    let Some(limit) = limit else {
        return Ok(S::default());
    };
    let capped = u8::try_from(limit).map_or(MAX, |limit| limit.min(MAX));
    new(capped).map_err(|_| {
        invalid(
            "invalid_limit",
            "limit must be at least 1",
            "integer 1..=100",
            &limit.to_string(),
        )
    })
}

/// The id that a filter names.
///
/// # Errors
///
/// [`ApiError::Validation`] for anything that is not `<prefix>_<ULID>`.
pub(crate) fn id_filter<I: FromStr>(
    parameter: &str,
    prefix: &str,
    raw: &str,
) -> Result<I, ApiError> {
    raw.parse().map_err(|_| {
        invalid(
            &format!("invalid_{parameter}"),
            &format!("{parameter} is not an identifier of this kind"),
            &format!("{prefix}_<ULID>"),
            raw,
        )
    })
}

/// The refusal of one query parameter.
pub(crate) fn invalid(code: &str, detail: &str, expected: &str, actual: &str) -> ApiError {
    ApiError::Validation {
        detail: detail.to_owned(),
        errors: vec![ValidationFieldError {
            code: code.to_owned(),
            detail: detail.to_owned(),
            rule: None,
            pointer: None,
            path: None,
            expected: Some(expected.to_owned()),
            actual: Some(actual.to_owned()),
            remediation: None,
        }],
    }
}

/// How an instant of the store is written on the wire.
pub(crate) fn rfc3339(instant: MicrosInstant) -> String {
    instant
        .to_datetime()
        .to_rfc3339_opts(SecondsFormat::Micros, true)
}

#[cfg(test)]
pub(crate) mod tests {
    use nebula_core::{ExecutionId, QuestionId};
    use nebula_storage_port::{ExecutionHistoryPageSize, dto::QuestionPageSize};

    use super::*;

    pub(crate) fn error_code(error: ApiError) -> String {
        match error {
            ApiError::Validation { errors, .. } => errors[0].code.clone(),
            other => panic!("expected a validation error, got {other:?}"),
        }
    }

    #[test]
    fn cursor_tokens_round_trip() {
        let cursor = Cursor {
            at: MicrosInstant::from_micros(1_759_665_600_123_456).unwrap(),
            id: ExecutionId::new(),
        };
        let token = cursor.encode().unwrap();
        assert_eq!(token.parse::<Cursor<ExecutionId>>().unwrap(), cursor);
    }

    #[test]
    fn foreign_or_tampered_tokens_are_rejected() {
        let wrong_version =
            URL_SAFE_NO_PAD.encode(format!(r#"{{"v":2,"t":1,"id":"{}"}}"#, ExecutionId::new()));
        let another_list =
            URL_SAFE_NO_PAD.encode(format!(r#"{{"v":1,"t":1,"id":"{}"}}"#, QuestionId::new()));
        let extra_field = URL_SAFE_NO_PAD.encode(format!(
            r#"{{"v":1,"t":1,"id":"{}","s":"ws"}}"#,
            ExecutionId::new()
        ));
        for token in [
            "not base64!".to_owned(),
            wrong_version,
            another_list,
            extra_field,
            "A".repeat(MAX_CURSOR_LEN + 1),
        ] {
            let Err(error) = token.parse::<Cursor<ExecutionId>>() else {
                panic!("{token} must be rejected");
            };
            assert_eq!(error_code(error), "invalid_cursor");
        }
    }

    #[test]
    fn limit_defaults_caps_and_rejects_zero() {
        let executions = |limit| page_size(limit, ExecutionHistoryPageSize::new);
        assert_eq!(executions(None).unwrap().get(), 20);
        assert_eq!(executions(Some(5000)).unwrap().get(), 100);
        assert_eq!(executions(Some(u32::MAX)).unwrap().get(), 100);
        assert_eq!(
            error_code(executions(Some(0)).unwrap_err()),
            "invalid_limit"
        );
        let questions = |limit| page_size(limit, QuestionPageSize::new);
        assert_eq!(questions(None).unwrap().get(), 20);
        assert_eq!(questions(Some(5000)).unwrap().get(), 100);
    }
}
