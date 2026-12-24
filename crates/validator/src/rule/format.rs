//! Texts with one strict spelling: dates, times, exact numbers, identifiers.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{
    foundation::Validate,
    validators::temporal::{Date, DateTime, Time, Uuid},
};

/// Most digits of a [`TextFormat::Decimal`].
///
/// A 96-bit decimal type, such as `rust_decimal::Decimal`, holds every number of
/// this length exactly.
pub const MAX_DECIMAL_DIGITS: usize = 28;

/// Most digits of one part of a [`TextFormat::Duration`].
const MAX_DURATION_DIGITS: usize = 9;

/// The spelling that [`Rule::format`](super::Rule::format) requires of a text.
///
/// JSON has no dates and no exact numbers, so they travel as text. A format says
/// what the text means, and the value stays a plain JSON string for everyone who
/// does not know the format.
///
/// The names follow the OpenAPI format registry where it has one.
///
/// ```
/// use nebula_validator::TextFormat;
///
/// assert!(TextFormat::Date.accepts("2026-02-28"));
/// assert!(!TextFormat::Date.accepts("2026-02-31"));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TextFormat {
    /// A calendar date: `2026-12-23`.
    Date,
    /// A time of day without a zone: `09:30:00`, with an optional fraction of a
    /// second.
    Time,
    /// An instant: `2026-12-23T09:30:00+03:00` or `2026-12-23T06:30:00Z`. The
    /// offset is required.
    DateTime,
    /// A length of time in weeks, or in days, hours, minutes and seconds: `P2W`,
    /// `P1DT12H`, `PT30S`. Years and months are refused, because their length
    /// depends on the date they are counted from.
    Duration,
    /// An exact decimal number of at most [`MAX_DECIMAL_DIGITS`] digits:
    /// `-12.50`. No exponent, no leading `+` and no thousands separator.
    Decimal,
    /// A whole number that fits `i64`. As text it survives a reader that keeps
    /// numbers as doubles, such as a browser.
    Int64,
    /// A UUID in its hyphenated form.
    Uuid,
}

impl TextFormat {
    /// Every format.
    pub const ALL: &'static [Self] = &[
        Self::Date,
        Self::Time,
        Self::DateTime,
        Self::Duration,
        Self::Decimal,
        Self::Int64,
        Self::Uuid,
    ];

    /// The name in the wire form of a rule.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Date => "date",
            Self::Time => "time",
            Self::DateTime => "date_time",
            Self::Duration => "duration",
            Self::Decimal => "decimal",
            Self::Int64 => "int64",
            Self::Uuid => "uuid",
        }
    }

    /// Whether `text` has this spelling.
    #[must_use]
    pub fn accepts(self, text: &str) -> bool {
        match self {
            Self::Date => Date.validate(text).is_ok(),
            Self::Time => Time.validate(text).is_ok(),
            // The validator also takes a space for the `T`, which ISO 8601 does not.
            Self::DateTime => {
                text.as_bytes().get(10) != Some(&b' ') && DateTime.validate(text).is_ok()
            },
            Self::Duration => is_duration(text),
            Self::Decimal => is_decimal(text),
            Self::Int64 => {
                split_integer(text).is_some_and(str::is_empty) && text.parse::<i64>().is_ok()
            },
            Self::Uuid => Uuid.validate(text).is_ok(),
        }
    }
}

impl fmt::Display for TextFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The rest of the text after its leading digits, when there is at least one.
fn after_digits(text: &str) -> Option<&str> {
    let rest = text.trim_start_matches(|c: char| c.is_ascii_digit());
    (rest.len() < text.len()).then_some(rest)
}

/// The rest of the text after a JSON integer, which has no leading zeros.
fn split_integer(text: &str) -> Option<&str> {
    let text = text.strip_prefix('-').unwrap_or(text);
    let rest = after_digits(text)?;
    let digits = text.len() - rest.len();
    (digits == 1 || !text.starts_with('0')).then_some(rest)
}

fn is_decimal(text: &str) -> bool {
    let Some(rest) = split_integer(text) else {
        return false;
    };
    let whole = rest.is_empty()
        || rest
            .strip_prefix('.')
            .and_then(after_digits)
            .is_some_and(str::is_empty);
    // The zero in `0.25` is not a digit of the number.
    let digits = text.trim_start_matches(['-', '0']);
    whole && digits.bytes().filter(u8::is_ascii_digit).count() <= MAX_DECIMAL_DIGITS
}

fn is_duration(text: &str) -> bool {
    let Some(text) = text.strip_prefix('P') else {
        return false;
    };
    if let Some(rest) = duration_part(text, 'W') {
        return rest.is_empty();
    }
    let days = duration_part(text, 'D');
    let Some(mut time) = days.unwrap_or(text).strip_prefix('T') else {
        return days.is_some_and(str::is_empty);
    };
    let mut parts = 0;
    for unit in ['H', 'M', 'S'] {
        if let Some(rest) = duration_part(time, unit) {
            time = rest;
            parts += 1;
        }
    }
    parts > 0 && time.is_empty()
}

/// The rest of the text after a number and its unit.
fn duration_part(text: &str, unit: char) -> Option<&str> {
    let rest = after_digits(text)?;
    if text.len() - rest.len() > MAX_DURATION_DIGITS {
        return None;
    }
    rest.strip_prefix(unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn check(format: TextFormat, accepted: &[&str], refused: &[&str]) {
        for text in accepted {
            assert!(format.accepts(text), "{format} should accept {text}");
        }
        for text in refused {
            assert!(!format.accepts(text), "{format} should refuse {text}");
        }
    }

    #[test]
    fn dates_and_times() {
        check(
            TextFormat::Date,
            &["2026-12-23", "2028-02-29"],
            &[
                "2026-02-31",
                "2026-02-29",
                "23.12.2026",
                "2026-1-2",
                "nope",
                "",
            ],
        );
        check(
            TextFormat::Time,
            &["09:30:00", "23:59:59.123"],
            &["09:30", "24:00:00", "09:30:00Z", "09:30:00."],
        );
        check(
            TextFormat::DateTime,
            &["2026-12-23T09:30:00Z", "2026-12-23T09:30:00.5+03:00"],
            &[
                "2026-12-23T09:30:00",
                "2026-12-23 09:30:00Z",
                "2026-02-31T09:30:00Z",
                "2026-12-23",
            ],
        );
    }

    #[test]
    fn durations() {
        check(
            TextFormat::Duration,
            &["PT30S", "P2W", "P1D", "P1DT12H", "PT1H5S", "PT0S"],
            &[
                "P",
                "PT",
                "P1DT",
                "P1M",
                "P1Y",
                "P1W2D",
                "PT5M1H",
                "PT0.5S",
                "-PT5S",
                "30s",
                "PT1234567890S",
            ],
        );
    }

    #[test]
    fn exact_numbers() {
        check(
            TextFormat::Decimal,
            &[
                "0",
                "-12.50",
                "12345678901234567.89",
                "0.0000000000000000000000000001",
                "1234567890123456789012345678",
            ],
            &[
                "12,5",
                "1e3",
                "+1",
                "01",
                ".5",
                "5.",
                "1 000",
                "-",
                "",
                "NaN",
                "12345678901234567890123456789",
            ],
        );
        check(
            TextFormat::Int64,
            &[
                "0",
                "-7",
                "9007199254740993",
                "9223372036854775807",
                "-9223372036854775808",
            ],
            &["9223372036854775808", "1.0", "01", "+1", "", "0x10"],
        );
    }

    #[test]
    fn identifiers() {
        check(
            TextFormat::Uuid,
            &["2a96d543-0b21-4834-a9de-bab739821928"],
            &["2a96d5430b214834a9debab739821928", "nope"],
        );
    }

    #[test]
    fn text_outside_ascii_is_refused_and_does_not_panic() {
        for text in [
            "двадцать третье декабря",
            "2026-12-2\u{0663}T09:30:00Z",
            "\u{663}",
            "P\u{663}D",
        ] {
            for format in [
                TextFormat::Date,
                TextFormat::Time,
                TextFormat::DateTime,
                TextFormat::Duration,
                TextFormat::Decimal,
                TextFormat::Int64,
                TextFormat::Uuid,
            ] {
                assert!(!format.accepts(text), "{format} should refuse {text}");
            }
        }
    }

    #[test]
    fn the_name_is_the_wire_name() {
        for format in [
            TextFormat::Date,
            TextFormat::Time,
            TextFormat::DateTime,
            TextFormat::Duration,
            TextFormat::Decimal,
            TextFormat::Int64,
            TextFormat::Uuid,
        ] {
            assert_eq!(serde_json::to_value(format).unwrap(), format.as_str());
        }
    }
}
