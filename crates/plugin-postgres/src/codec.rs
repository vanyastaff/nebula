//! JSON to the binary form of PostgreSQL's types and back:
//! <https://www.postgresql.org/docs/current/protocol-message-types.html> and
//! the `*_send` functions of the server.
//!
//! The server says which type a parameter or a column has. A type that is not
//! here is refused with the advice to go through `text`, which every type can.

use std::fmt::Write as _;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, Timelike as _, Utc};
use serde_json::{Number, Value};
use sqlx::{
    Encode, Postgres, Type, TypeInfo as _,
    encode::IsNull,
    error::BoxDynError,
    postgres::{PgArgumentBuffer, PgTypeInfo, PgTypeKind},
};

/// A type with a JSON form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scalar {
    Bool,
    Int2,
    Int4,
    Int8,
    Oid,
    Float4,
    Float8,
    Numeric,
    /// Text, and every type whose binary form is its text, such as an enum.
    Text,
    Json,
    Jsonb,
    Uuid,
    Bytea,
    Date,
    Time,
    Timestamp,
    TimestampTz,
}

/// What a parameter or a column holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape {
    One(Scalar),
    /// An array of elements of the type `oid`.
    Many {
        element: Scalar,
        oid: u32,
    },
}

impl Scalar {
    fn of(ty: &PgTypeInfo) -> Option<Self> {
        // The numbers of the built-in types never change:
        // src/include/catalog/pg_type.dat.
        if let Some(known) = match ty.oid()?.0 {
            16 => Some(Self::Bool),
            17 => Some(Self::Bytea),
            20 => Some(Self::Int8),
            21 => Some(Self::Int2),
            23 => Some(Self::Int4),
            26 => Some(Self::Oid),
            // text, name, xml, unknown, bpchar, varchar
            25 | 19 | 142 | 705 | 1042 | 1043 => Some(Self::Text),
            114 => Some(Self::Json),
            700 => Some(Self::Float4),
            701 => Some(Self::Float8),
            1082 => Some(Self::Date),
            1083 => Some(Self::Time),
            1114 => Some(Self::Timestamp),
            1184 => Some(Self::TimestampTz),
            1700 => Some(Self::Numeric),
            2950 => Some(Self::Uuid),
            3802 => Some(Self::Jsonb),
            _ => None,
        } {
            return Some(known);
        }
        match ty.kind() {
            PgTypeKind::Enum(_) => Some(Self::Text),
            PgTypeKind::Domain(base) => Self::of(base),
            _ => ty
                .name()
                .eq_ignore_ascii_case("citext")
                .then_some(Self::Text),
        }
    }

    /// What a parameter of the type has to be.
    fn expects(self) -> &'static str {
        match self {
            Self::Bool => "true or false",
            Self::Int2 | Self::Int4 | Self::Int8 | Self::Oid => {
                "a whole number in the range of its type"
            },
            Self::Float4 | Self::Float8 | Self::Numeric => "a number",
            Self::Text => "a text, a number or true or false",
            Self::Json | Self::Jsonb => "JSON",
            Self::Uuid => "a UUID",
            Self::Bytea => "bytes in Base64",
            Self::Date => "a date such as 2026-01-31",
            Self::Time => "a time such as 08:30:00",
            Self::Timestamp => {
                "a time without an offset such as 2026-01-31T08:30:00, or a cast to timestamptz in the SQL"
            },
            Self::TimestampTz => "a time with its offset such as 2026-01-31T08:30:00Z",
        }
    }
}

impl Shape {
    /// The shape of `ty`, or `None` for a type without a JSON form.
    pub(crate) fn of(ty: &PgTypeInfo) -> Option<Self> {
        match ty.kind() {
            PgTypeKind::Array(element) => Some(Self::Many {
                element: Scalar::of(element)?,
                oid: element.oid()?.0,
            }),
            PgTypeKind::Domain(base) => Self::of(base),
            _ => Scalar::of(ty).map(Self::One),
        }
    }
}

/// One encoded parameter.
#[derive(Debug)]
pub(crate) struct Parameter {
    ty: PgTypeInfo,
    /// `None` is `NULL`.
    bytes: Option<Vec<u8>>,
}

impl Parameter {
    /// `value` as the type `ty` of the server.
    ///
    /// # Errors
    ///
    /// What a value of the type has to be.
    pub(crate) fn new(value: &Value, ty: &PgTypeInfo) -> Result<Self, &'static str> {
        const NO_FORM: &str = "a type that is written as text: use $1::text::the_type in the SQL";

        let bytes = if value.is_null() {
            None
        } else {
            let mut bytes = Vec::new();
            match Shape::of(ty).ok_or(NO_FORM)? {
                Shape::One(scalar) => {
                    put(scalar, value, &mut bytes).ok_or_else(|| scalar.expects())?;
                },
                Shape::Many { element, oid } => {
                    put_array(element, oid, value, &mut bytes)
                        .ok_or("a list, each item of the type of the array")?;
                },
            }
            Some(bytes)
        };
        Ok(Self {
            ty: ty.clone(),
            bytes,
        })
    }
}

impl Type<Postgres> for Parameter {
    /// Not the type of a value, which [`Encode::produces`] tells.
    fn type_info() -> PgTypeInfo {
        <str as Type<Postgres>>::type_info()
    }
}

impl Encode<'_, Postgres> for Parameter {
    fn encode_by_ref(&self, buffer: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        Ok(match &self.bytes {
            Some(bytes) => {
                buffer.extend_from_slice(bytes);
                IsNull::No
            },
            None => IsNull::Yes,
        })
    }

    fn produces(&self) -> Option<PgTypeInfo> {
        Some(self.ty.clone())
    }
}

/// Writes `value` as `scalar`, or `None` when it is no such value.
fn put(scalar: Scalar, value: &Value, out: &mut Vec<u8>) -> Option<()> {
    match scalar {
        Scalar::Bool => out.push(value.as_bool()?.into()),
        Scalar::Int2 => out.extend(i16::try_from(whole(value)?).ok()?.to_be_bytes()),
        Scalar::Int4 => out.extend(i32::try_from(whole(value)?).ok()?.to_be_bytes()),
        Scalar::Int8 => out.extend(whole(value)?.to_be_bytes()),
        Scalar::Oid => out.extend(u32::try_from(whole(value)?).ok()?.to_be_bytes()),
        Scalar::Float4 => {
            let wide = float(value)?;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "real has the precision of f32; what is out of its range is refused"
            )]
            let narrow = wide as f32;
            if narrow.is_infinite() && wide.is_finite() {
                return None;
            }
            out.extend(narrow.to_be_bytes());
        },
        Scalar::Float8 => out.extend(float(value)?.to_be_bytes()),
        Scalar::Numeric => match value {
            Value::Number(number) => put_numeric(&number.to_string(), out)?,
            Value::String(text) => put_numeric(text.trim(), out)?,
            _ => return None,
        },
        Scalar::Text => match value {
            // The server's text cannot hold a zero byte.
            Value::String(text) if !text.contains('\0') => out.extend(text.as_bytes()),
            Value::Number(_) | Value::Bool(_) => out.extend(value.to_string().as_bytes()),
            _ => return None,
        },
        Scalar::Json | Scalar::Jsonb => {
            if scalar == Scalar::Jsonb {
                out.push(JSONB_VERSION);
            }
            serde_json::to_writer(out, value).ok()?;
        },
        Scalar::Uuid => out.extend(uuid::Uuid::parse_str(value.as_str()?).ok()?.as_bytes()),
        Scalar::Bytea => out.extend(STANDARD.decode(value.as_str()?).ok()?),
        Scalar::Date => {
            let days = match value.as_str()? {
                INFINITY => i32::MAX,
                MINUS_INFINITY => i32::MIN,
                text => {
                    let days = text.parse::<NaiveDate>().ok()? - epoch()?.date();
                    i32::try_from(days.num_days()).ok()?
                },
            };
            out.extend(days.to_be_bytes());
        },
        Scalar::Time => {
            let time = value.as_str()?.parse::<NaiveTime>().ok()?;
            let micros = i64::from(time.num_seconds_from_midnight()) * MICROS
                + i64::from(time.nanosecond() / 1_000);
            out.extend(micros.to_be_bytes());
        },
        Scalar::Timestamp | Scalar::TimestampTz => {
            let micros = match value.as_str()? {
                INFINITY => i64::MAX,
                MINUS_INFINITY => i64::MIN,
                text => {
                    let at = if scalar == Scalar::Timestamp {
                        local_time(text)?
                    } else {
                        DateTime::parse_from_rfc3339(text).ok()?.naive_utc()
                    };
                    (at - epoch()?).num_microseconds()?
                },
            };
            out.extend(micros.to_be_bytes());
        },
    }
    Some(())
}

const JSONB_VERSION: u8 = 1;
const MICROS: i64 = 1_000_000;
const INFINITY: &str = "infinity";
const MINUS_INFINITY: &str = "-infinity";

/// The moment the server counts dates and times from.
fn epoch() -> Option<NaiveDateTime> {
    NaiveDate::from_ymd_opt(2000, 1, 1)?.and_hms_opt(0, 0, 0)
}

fn local_time(text: &str) -> Option<NaiveDateTime> {
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
}

/// A whole number, also as `5.0` and as a text: JSON of other programs holds
/// no larger ones than 2^53.
fn whole(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            let float = number.as_f64()?;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "a whole number up to 2^53 fits both types"
            )]
            (float.fract() == 0.0 && float.abs() <= 9_007_199_254_740_992.0).then_some(float as i64)
        }),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn float(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// The most digits and the largest exponent of a decimal: enough for money and
/// measurements, and `1e100000` does not become as many zeros.
const MAX_DECIMAL: usize = 1_000;
const NUMERIC_NEGATIVE: u16 = 0x4000;
const NUMERIC_NAN: u16 = 0xC000;
const NUMERIC_INFINITY: u16 = 0xD000;
const NUMERIC_MINUS_INFINITY: u16 = 0xF000;

/// A decimal as groups of four digits, `weight` the power of 10,000 of the
/// first and `scale` the number of digits after the point.
fn put_numeric(text: &str, out: &mut Vec<u8>) -> Option<()> {
    let special = match text {
        "NaN" => Some(NUMERIC_NAN),
        "Infinity" => Some(NUMERIC_INFINITY),
        "-Infinity" => Some(NUMERIC_MINUS_INFINITY),
        _ => None,
    };
    if let Some(sign) = special {
        out.extend([0; 4]);
        out.extend(sign.to_be_bytes());
        out.extend([0; 2]);
        return Some(());
    }
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i16>().ok()?),
        None => (unsigned, 0),
    };
    let (before, after) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits: String = [before, after].concat();
    if digits.is_empty()
        || digits.len() > MAX_DECIMAL
        || usize::from(exponent.unsigned_abs()) > MAX_DECIMAL
        || !digits.bytes().all(|digit| digit.is_ascii_digit())
    {
        return None;
    }

    // Where the point is, after the exponent moved it, in four-digit steps.
    let mut point = i64::try_from(before.len()).ok()? + i64::from(exponent);
    let scale = (i64::try_from(digits.len()).ok()? - point).max(0);
    if point < 0 {
        digits.insert_str(0, &"0".repeat(usize::try_from(-point).ok()?));
        point = 0;
    }
    let mut point = usize::try_from(point).ok()?;
    if digits.len() < point {
        digits.push_str(&"0".repeat(point - digits.len()));
    }
    let lead = point.next_multiple_of(4) - point;
    digits.insert_str(0, &"0".repeat(lead));
    point += lead;
    digits.push_str(&"0".repeat(digits.len().next_multiple_of(4) - digits.len()));

    let groups: Vec<i16> = digits
        .as_bytes()
        .chunks(4)
        .map(|group| {
            group
                .iter()
                .fold(0, |number, digit| number * 10 + i16::from(digit - b'0'))
        })
        .collect();
    let leading = groups.iter().take_while(|group| **group == 0).count();
    let groups = groups.get(leading..)?;
    let trailing = groups.iter().rev().take_while(|group| **group == 0).count();
    let groups = groups.get(..groups.len() - trailing)?;
    let weight = i16::try_from(point / 4).ok()? - 1 - i16::try_from(leading).ok()?;

    out.extend(i16::try_from(groups.len()).ok()?.to_be_bytes());
    out.extend(if groups.is_empty() { 0 } else { weight }.to_be_bytes());
    let sign = if negative && !groups.is_empty() {
        NUMERIC_NEGATIVE
    } else {
        0
    };
    out.extend(sign.to_be_bytes());
    out.extend(i16::try_from(scale).ok()?.to_be_bytes());
    out.extend(groups.iter().flat_map(|group| group.to_be_bytes()));
    Some(())
}

fn put_array(element: Scalar, oid: u32, value: &Value, out: &mut Vec<u8>) -> Option<()> {
    let items = value.as_array()?;
    let dimensions = i32::from(!items.is_empty());
    out.extend(dimensions.to_be_bytes());
    out.extend(i32::from(items.iter().any(Value::is_null)).to_be_bytes());
    out.extend(oid.to_be_bytes());
    if !items.is_empty() {
        out.extend(i32::try_from(items.len()).ok()?.to_be_bytes());
        // The first index.
        out.extend(1_i32.to_be_bytes());
    }
    for item in items {
        if item.is_null() {
            out.extend((-1_i32).to_be_bytes());
            continue;
        }
        let mut bytes = Vec::new();
        put(element, item, &mut bytes)?;
        out.extend(i32::try_from(bytes.len()).ok()?.to_be_bytes());
        out.extend(bytes);
    }
    Some(())
}

/// Reads one value of a row, or `None` for bytes that are not what the type
/// says, and for a date no calendar here reaches.
pub(crate) fn read(shape: Shape, mut bytes: &[u8]) -> Option<Value> {
    match shape {
        Shape::One(scalar) => read_scalar(scalar, bytes),
        Shape::Many { element, .. } => {
            let value = read_array(element, &mut bytes)?;
            bytes.is_empty().then_some(value)
        },
    }
}

fn read_scalar(scalar: Scalar, bytes: &[u8]) -> Option<Value> {
    Some(match scalar {
        Scalar::Bool => Value::Bool(u8::from_be_bytes(bytes.try_into().ok()?) != 0),
        Scalar::Int2 => i16::from_be_bytes(bytes.try_into().ok()?).into(),
        Scalar::Int4 => i32::from_be_bytes(bytes.try_into().ok()?).into(),
        Scalar::Int8 => i64::from_be_bytes(bytes.try_into().ok()?).into(),
        Scalar::Oid => u32::from_be_bytes(bytes.try_into().ok()?).into(),
        // Through its shortest text, so that 0.1 stays 0.1.
        Scalar::Float4 => {
            let text = f32::from_be_bytes(bytes.try_into().ok()?).to_string();
            read_float(text.parse().ok()?)
        },
        Scalar::Float8 => read_float(f64::from_be_bytes(bytes.try_into().ok()?)),
        Scalar::Numeric => Value::String(read_numeric(bytes)?),
        Scalar::Text => Value::String(std::str::from_utf8(bytes).ok()?.to_owned()),
        Scalar::Json => serde_json::from_slice(bytes).ok()?,
        Scalar::Jsonb => {
            let (&JSONB_VERSION, document) = bytes.split_first()? else {
                return None;
            };
            serde_json::from_slice(document).ok()?
        },
        Scalar::Uuid => uuid::Uuid::from_slice(bytes).ok()?.to_string().into(),
        Scalar::Bytea => STANDARD.encode(bytes).into(),
        Scalar::Date => match i32::from_be_bytes(bytes.try_into().ok()?) {
            i32::MAX => INFINITY.into(),
            i32::MIN => MINUS_INFINITY.into(),
            days => epoch()?
                .date()
                .checked_add_signed(TimeDelta::try_days(days.into())?)?
                .to_string()
                .into(),
        },
        Scalar::Time => read_time(i64::from_be_bytes(bytes.try_into().ok()?)).into(),
        Scalar::Timestamp | Scalar::TimestampTz => {
            match i64::from_be_bytes(bytes.try_into().ok()?) {
                i64::MAX => INFINITY.into(),
                i64::MIN => MINUS_INFINITY.into(),
                micros => {
                    let at = epoch()?.checked_add_signed(TimeDelta::microseconds(micros))?;
                    if scalar == Scalar::Timestamp {
                        at.format("%Y-%m-%dT%H:%M:%S%.f").to_string()
                    } else {
                        at.and_local_timezone(Utc)
                            .single()?
                            .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
                    }
                    .into()
                },
            }
        },
    })
}

/// JSON has no number for the other three.
fn read_float(float: f64) -> Value {
    Number::from_f64(float).map_or_else(
        || {
            let name = if float.is_nan() {
                "NaN"
            } else if float > 0.0 {
                "Infinity"
            } else {
                "-Infinity"
            };
            name.into()
        },
        Value::Number,
    )
}

/// By hand, because a day of the server may end at 24:00:00.
fn read_time(micros: i64) -> String {
    let seconds = micros.div_euclid(MICROS);
    let mut text = format!(
        "{:02}:{:02}:{:02}",
        seconds / 3_600,
        seconds / 60 % 60,
        seconds % 60
    );
    let rest = micros.rem_euclid(MICROS);
    if rest != 0 {
        // Writing to a string cannot fail.
        let _ = write!(text, ".{rest:06}");
    }
    text
}

/// As text, because a JSON number would round it.
fn read_numeric(mut bytes: &[u8]) -> Option<String> {
    let count = usize::try_from(take_i16(&mut bytes)?).ok()?;
    let weight = take_i16(&mut bytes)?;
    #[expect(clippy::cast_sign_loss, reason = "the sign is a set of bits")]
    let sign = take_i16(&mut bytes)? as u16;
    let scale = usize::try_from(take_i16(&mut bytes)?).ok()?;
    match sign {
        NUMERIC_NAN => return Some("NaN".to_owned()),
        NUMERIC_INFINITY => return Some("Infinity".to_owned()),
        NUMERIC_MINUS_INFINITY => return Some("-Infinity".to_owned()),
        _ => {},
    }
    let groups = (0..count)
        .map(|_| take_i16(&mut bytes).filter(|group| (0..10_000).contains(group)))
        .collect::<Option<Vec<_>>>()?;
    if !bytes.is_empty() {
        return None;
    }
    // The group of a power of 10,000; those that are all zeros may be left out.
    let group = |power: i32| {
        usize::try_from(i32::from(weight) - power)
            .ok()
            .and_then(|index| groups.get(index))
            .copied()
            .unwrap_or_default()
    };

    let mut text = String::new();
    if sign == NUMERIC_NEGATIVE {
        text.push('-');
    }
    let first = i32::from(weight).max(0);
    let _ = write!(text, "{}", group(first));
    for power in (0..first).rev() {
        let _ = write!(text, "{:04}", group(power));
    }
    if scale > 0 {
        text.push('.');
        let end = text.len() + scale;
        let mut power = -1;
        while text.len() < end {
            let _ = write!(text, "{:04}", group(power));
            power -= 1;
        }
        text.truncate(end);
    }
    Some(text)
}

/// The dimensions of an array and then its elements, those of the last
/// dimension next to each other.
fn read_array(element: Scalar, bytes: &mut &[u8]) -> Option<Value> {
    /// As the server's own limit.
    const MAX_DIMENSIONS: i32 = 6;

    let dimensions = take_i32(bytes)?;
    let _has_nulls = take_i32(bytes)?;
    let _element_type = take_i32(bytes)?;
    if !(0..=MAX_DIMENSIONS).contains(&dimensions) {
        return None;
    }
    let mut lengths = Vec::new();
    for _ in 0..dimensions {
        lengths.push(usize::try_from(take_i32(bytes)?).ok()?);
        let _first_index = take_i32(bytes)?;
    }
    // Every element has a length of four bytes at least.
    let count = lengths
        .iter()
        .try_fold(1_usize, |count, length| count.checked_mul(*length))?;
    if lengths.is_empty() || count == 0 {
        return Some(Value::Array(Vec::new()));
    }
    if count > bytes.len() / 4 {
        return None;
    }
    read_dimension(element, &lengths, bytes)
}

fn read_dimension(element: Scalar, lengths: &[usize], bytes: &mut &[u8]) -> Option<Value> {
    let Some((length, inner)) = lengths.split_first() else {
        let Ok(length) = usize::try_from(take_i32(bytes)?) else {
            // -1 is NULL.
            return Some(Value::Null);
        };
        let (value, rest) = bytes.split_at_checked(length)?;
        *bytes = rest;
        return read_scalar(element, value);
    };
    (0..*length)
        .map(|_| read_dimension(element, inner, bytes))
        .collect::<Option<Vec<_>>>()
        .map(Value::Array)
}

fn take_i16(bytes: &mut &[u8]) -> Option<i16> {
    let (value, rest) = bytes.split_first_chunk()?;
    *bytes = rest;
    Some(i16::from_be_bytes(*value))
}

fn take_i32(bytes: &mut &[u8]) -> Option<i32> {
    let (value, rest) = bytes.split_first_chunk()?;
    *bytes = rest;
    Some(i32::from_be_bytes(*value))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::*;

    fn written(scalar: Scalar, value: &Value) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        put(scalar, value, &mut bytes).map(|()| bytes)
    }

    /// The bytes are those of `numeric_send`, read from a server.
    #[rstest]
    #[case::nothing(json!("0"), &[0, 0, 0, 0], "0")]
    #[case::cents(json!("12.50"), &[2, 0, 0, 2, 12, 5000], "12.50")]
    #[case::groups(json!(123_456_789), &[3, 2, 0, 0, 1, 2345, 6789], "123456789")]
    #[case::small(json!("-1e-5"), &[1, -2, 0x4000, 5, 1000], "-0.00001")]
    #[case::round(json!("10000"), &[1, 1, 0, 0, 1], "10000")]
    #[case::minus_nothing(json!("-0.0"), &[0, 0, 0, 1], "0.0")]
    fn a_decimal_is_exact(#[case] value: Value, #[case] words: &[i16], #[case] text: &str) {
        let bytes = written(Scalar::Numeric, &value).expect("a decimal");
        let expected: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
        assert_eq!(bytes, expected);
        assert_eq!(read_numeric(&bytes).as_deref(), Some(text));
    }

    #[rstest]
    #[case::half(Scalar::Int4, json!(1.5))]
    #[case::beyond_a_double(Scalar::Int8, json!(1e17))]
    #[case::out_of_range(Scalar::Int4, json!(2_147_483_648_i64))]
    #[case::negative_oid(Scalar::Oid, json!(-1))]
    #[case::text_for_bool(Scalar::Bool, json!("true"))]
    #[case::beyond_a_float(Scalar::Float4, json!(1e300))]
    #[case::object_for_text(Scalar::Text, json!({"a": 1}))]
    #[case::zero_byte(Scalar::Text, json!("a\0"))]
    #[case::no_digits(Scalar::Numeric, json!("."))]
    #[case::two_points(Scalar::Numeric, json!("1.2.3"))]
    #[case::many_zeros(Scalar::Numeric, json!("1e30000"))]
    #[case::no_such_day(Scalar::Date, json!("2026-02-30"))]
    #[case::offset(Scalar::Timestamp, json!("2026-01-31T08:30:00Z"))]
    #[case::no_offset(Scalar::TimestampTz, json!("2026-01-31T08:30:00"))]
    #[case::base64(Scalar::Bytea, json!("not base64"))]
    #[case::uuid(Scalar::Uuid, json!("not a uuid"))]
    fn another_value_is_refused(#[case] scalar: Scalar, #[case] value: Value) {
        assert_eq!(written(scalar, &value), None);
    }

    #[test]
    fn a_torn_answer_is_not_a_value() {
        let mut bytes = Vec::new();
        put_array(Scalar::Text, 25, &json!(["a", null, "bc"]), &mut bytes).expect("a list");
        let shape = Shape::Many {
            element: Scalar::Text,
            oid: 25,
        };
        assert_eq!(read(shape, &bytes), Some(json!(["a", null, "bc"])));
        for end in 0..bytes.len() {
            assert_eq!(read(shape, &bytes[..end]), None, "{end}");
        }
        // A length that the bytes cannot hold is no reason to reserve it.
        bytes[12..16].copy_from_slice(&i32::MAX.to_be_bytes());
        assert_eq!(read(shape, &bytes), None);

        let number = written(Scalar::Numeric, &json!("12.5")).expect("a decimal");
        for end in 0..number.len() {
            assert_eq!(read_numeric(&number[..end]), None, "{end}");
        }
    }
}
