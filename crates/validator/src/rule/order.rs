//! The order of two values as a person means it, not as their text sorts.

use std::cmp::Ordering;

use serde_json::Value;

use super::{TextFormat, helpers::json_number_cmp};

/// Which of two values comes first; `None` when they have no common order.
///
/// Numbers go by size. Texts have an order only when both are written in one
/// format that has it: `"9"` is less than `"10"`, and an instant is compared
/// with its offset. No text fits two of these formats that differ in order, so
/// the texts alone say which one is meant.
pub(super) fn compare_values(left: &Value, right: &Value) -> Option<Ordering> {
    match (left, right) {
        (Value::Number(_), Value::Number(right)) => json_number_cmp(left, right),
        (Value::String(left), Value::String(right)) => TextFormat::ALL
            .iter()
            .filter(|format| format.accepts(left) && format.accepts(right))
            .find_map(|format| format.compare(left, right)),
        _ => None,
    }
}

impl TextFormat {
    /// Whether its texts have an order: a date is before another, a UUID is not.
    ///
    /// ```
    /// use nebula_validator::TextFormat;
    ///
    /// assert!(TextFormat::Date.has_order());
    /// assert!(!TextFormat::Uuid.has_order());
    /// ```
    #[must_use]
    pub const fn has_order(self) -> bool {
        !matches!(self, Self::Uuid)
    }

    /// Compare two texts that this format accepts.
    fn compare(self, left: &str, right: &str) -> Option<Ordering> {
        match self {
            // Each part has a fixed width.
            Self::Date => Some(left.cmp(right)),
            Self::Time => compare_by(clock, left, right),
            Self::DateTime => compare_by(instant, left, right),
            Self::Duration => compare_by(seconds, left, right),
            Self::Decimal | Self::Int64 => Some(compare_decimals(left, right)),
            Self::Uuid => None,
        }
    }
}

fn compare_by<'a, T: Ord>(
    key: impl Fn(&'a str) -> Option<T>,
    left: &'a str,
    right: &'a str,
) -> Option<Ordering> {
    Some(key(left)?.cmp(&key(right)?))
}

/// The digits after the point. The zeros at the end say nothing, and without
/// them the digits sort as the fractions do.
fn fraction(text: &str) -> &str {
    text.trim_end_matches('0')
}

/// Seconds since midnight, the fraction of the last one, and the rest of the text.
fn split_clock(text: &str) -> Option<(i64, &str, &str)> {
    let part = |from: usize| text.get(from..from + 2)?.parse::<i64>().ok();
    let seconds = part(0)? * 3600 + part(3)? * 60 + part(6)?;
    let rest = text.get(8..)?;
    let Some(digits) = rest.strip_prefix('.') else {
        return Some((seconds, "", rest));
    };
    let rest = digits.trim_start_matches(|c: char| c.is_ascii_digit());
    let digits = &digits[..digits.len() - rest.len()];
    Some((seconds, fraction(digits), rest))
}

fn clock(text: &str) -> Option<(i64, &str)> {
    split_clock(text).map(|(seconds, fraction, _)| (seconds, fraction))
}

/// Seconds since 1970-01-01T00:00:00Z and the fraction of the last one.
fn instant(text: &str) -> Option<(i64, &str)> {
    let number = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let days = days_from_epoch(number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (seconds, fraction, zone) = split_clock(text.get(11..)?)?;
    let offset = match zone.as_bytes().first()? {
        b'Z' | b'z' => 0,
        sign => {
            let minutes =
                zone.get(1..3)?.parse::<i64>().ok()? * 60 + zone.get(4..6)?.parse::<i64>().ok()?;
            if *sign == b'-' { -minutes } else { minutes }
        },
    };
    Some((days * 86_400 + seconds - offset * 60, fraction))
}

/// Days from 1970-01-01 in the Gregorian calendar.
///
/// The year is counted from March, so that the leap day is its last one.
const fn days_from_epoch(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let month = (month + 9) % 12;
    let leap_days = year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400);
    year * 365 + leap_days + (month * 153 + 2) / 5 + day - 1 - 719_468
}

/// The length of a duration in seconds.
fn seconds(text: &str) -> Option<u64> {
    let mut total = 0;
    let mut number = "";
    let mut rest = text.strip_prefix('P')?;
    let mut in_time = false;
    while !rest.is_empty() {
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits > 0 {
            (number, rest) = rest.split_at(digits);
        }
        let mut chars = rest.chars();
        let unit = match chars.next()? {
            'T' => {
                in_time = true;
                0
            },
            'W' => 7 * 86_400,
            'D' => 86_400,
            'H' => 3600,
            'M' if in_time => 60,
            'S' => 1,
            _ => return None,
        };
        rest = chars.as_str();
        if unit > 0 {
            total += number.parse::<u64>().ok()? * unit;
        }
    }
    Some(total)
}

/// Compare two decimals digit by digit, because a double holds only some of them.
fn compare_decimals(left: &str, right: &str) -> Ordering {
    let (left_negative, left) = magnitude(left);
    let (right_negative, right) = magnitude(right);
    match (left_negative, right_negative) {
        (false, true) => Ordering::Greater,
        (true, false) => Ordering::Less,
        (false, false) => left.cmp(&right),
        (true, true) => right.cmp(&left),
    }
}

/// Whether the number is below zero, and its size in a form that sorts by size.
fn magnitude(text: &str) -> (bool, (usize, &str, &str)) {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text),
    };
    let (whole, part) = digits.split_once('.').unwrap_or((digits, ""));
    let size = (whole.len(), whole, fraction(part));
    // `-0` is the same number as `0`.
    (negative && size != (1, "0", ""), size)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Each text comes before the next one, and is equal to itself.
    #[track_caller]
    fn ascending(texts: &[&str]) {
        for (index, left) in texts.iter().enumerate() {
            for (other, right) in texts.iter().enumerate() {
                assert_eq!(
                    compare_values(&json!(left), &json!(right)),
                    Some(index.cmp(&other)),
                    "{left} and {right}"
                );
            }
        }
    }

    #[track_caller]
    fn equal(left: &str, right: &str) {
        let order = compare_values(&json!(left), &json!(right));
        assert_eq!(order, Some(Ordering::Equal), "{left} and {right}");
    }

    #[test]
    fn dates_and_times_go_by_the_calendar() {
        ascending(&["0000-01-01", "1999-12-31", "2026-02-28", "2026-10-01"]);
        ascending(&[
            "00:00:00",
            "09:30:00",
            "09:30:00.05",
            "09:30:00.5",
            "10:00:00",
        ]);
        equal("09:30:00", "09:30:00.000");
    }

    #[test]
    fn instants_go_by_their_offsets() {
        ascending(&[
            "1969-12-31T23:59:59Z",
            "1970-01-01T00:00:00Z",
            "2026-12-24T09:00:00+03:00",
            "2026-12-24T07:00:00Z",
            "2026-12-24T07:00:00.25Z",
            "2026-12-24T03:00:00-05:00",
        ]);
        equal("2026-12-24T01:30:00+03:00", "2026-12-23T22:30:00Z");
        equal("2028-02-29T23:00:00-02:00", "2028-03-01T01:00:00Z");
        equal("2027-01-01T00:00:00+00:30", "2026-12-31T23:30:00.0z");
    }

    #[test]
    fn days_are_counted_through_leap_years() {
        let mut expected = days_from_epoch(1899, 12, 31);
        for year in 1900..=2101 {
            let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            let february = if leap { 29 } else { 28 };
            for (month, days) in (1..).zip([31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]) {
                for day in 1..=days {
                    expected += 1;
                    assert_eq!(days_from_epoch(year, month, day), expected);
                }
            }
        }
        assert_eq!(days_from_epoch(1970, 1, 1), 0);
    }

    #[test]
    fn durations_go_by_their_length() {
        ascending(&[
            "PT0S", "PT59S", "PT1M", "PT1H", "PT1H5S", "P1D", "P1DT12H", "P2W",
        ]);
        equal("PT90M", "PT1H30M");
        equal("P7D", "P1W");
        ascending(&["P999999998W", "P999999999W"]);
    }

    #[test]
    fn exact_numbers_go_by_their_size() {
        ascending(&[
            "-10", "-9.5", "-9.05", "0", "0.05", "0.5", "9", "10", "10.01",
        ]);
        ascending(&["9007199254740992", "9007199254740993"]);
        ascending(&["12345678901234567890.12", "12345678901234567890.13"]);
        equal("1.50", "1.5");
        equal("-0.0", "0");
    }

    #[test]
    fn json_numbers_go_by_their_size() {
        for (left, right, order) in [
            (json!(9), json!(10), Ordering::Less),
            (json!(1.5), json!(1), Ordering::Greater),
            (json!(-1), json!(u64::MAX), Ordering::Less),
            (json!(2), json!(2.0), Ordering::Equal),
        ] {
            assert_eq!(compare_values(&left, &right), Some(order));
        }
    }

    #[test]
    fn other_values_have_no_common_order() {
        for (left, right) in [
            (json!("a"), json!("b")),
            (json!("2026-12-24"), json!("09:30:00")),
            (json!("10"), json!(9)),
            (json!(true), json!(false)),
            (json!([1]), json!([2])),
            (
                json!("6ba7b810-9dad-11d1-80b4-00c04fd430c8"),
                json!("6ba7b811-9dad-11d1-80b4-00c04fd430c8"),
            ),
        ] {
            assert_eq!(compare_values(&left, &right), None, "{left} and {right}");
        }
    }
}
