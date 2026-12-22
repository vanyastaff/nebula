//! Typed field-path with dot/array-index notation.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize};
use smallvec::{SmallVec, smallvec};

use crate::{error::ValidationError, key::FieldKey};

/// One segment of a field path.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PathSegment {
    /// Object key.
    Key(FieldKey),
    /// List index.
    Index(usize),
}

impl From<FieldKey> for PathSegment {
    fn from(k: FieldKey) -> Self {
        Self::Key(k)
    }
}

impl From<usize> for PathSegment {
    fn from(i: usize) -> Self {
        Self::Index(i)
    }
}

impl fmt::Display for PathSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Key(k) => f.write_str(k.as_str()),
            Self::Index(i) => write!(f, "[{i}]"),
        }
    }
}

/// Typed reference to a declared location in a schema field tree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldPath(SmallVec<[PathSegment; 4]>);

impl FieldPath {
    /// Empty (root) path.
    #[must_use]
    pub fn root() -> Self {
        Self(SmallVec::new())
    }

    /// Parse a dotted/bracketed string (e.g. `a.b[0].c`).
    ///
    /// # Errors
    ///
    /// Returns `invalid_path` when the input has invalid separators, keys, or
    /// index syntax.
    pub fn parse(s: &str) -> Result<Self, ValidationError> {
        if s.is_empty() {
            return Err(Self::err(s, "empty path"));
        }
        let mut segments: SmallVec<[PathSegment; 4]> = smallvec![];
        let mut rest = s;
        let mut first = true;

        while !rest.is_empty() {
            if first {
                first = false;
            } else if let Some(after) = rest.strip_prefix('.') {
                if after.is_empty() || after.starts_with('.') || after.starts_with('[') {
                    return Err(Self::err(s, "invalid separator usage"));
                }
                rest = after;
            }

            // A leading `[` (an index-first path like `[0]` or `[0].foo`) has no
            // key segment at this position — fall through to the bracket loop.
            // Otherwise extract the key up to the next `.`/`[`.
            if !rest.starts_with('[') {
                let end = rest.find(['.', '[']).unwrap_or(rest.len());
                if end == 0 {
                    return Err(Self::err(s, "missing key"));
                }
                let key_lit = &rest[..end];
                let key =
                    FieldKey::new(key_lit).map_err(|_| Self::err(s, "invalid key in path"))?;
                segments.push(PathSegment::Key(key));
                rest = &rest[end..];
            }

            while let Some(after_open) = rest.strip_prefix('[') {
                let close = after_open
                    .find(']')
                    .ok_or_else(|| Self::err(s, "unclosed bracket"))?;
                let digits = &after_open[..close];
                if digits.is_empty() {
                    return Err(Self::err(s, "empty index"));
                }
                let idx: usize = digits
                    .parse()
                    .map_err(|_| Self::err(s, "non-numeric index"))?;
                segments.push(PathSegment::Index(idx));
                rest = &after_open[close + 1..];
                if !rest.is_empty() && !rest.starts_with('.') && !rest.starts_with('[') {
                    return Err(Self::err(s, "missing separator after index"));
                }
            }
        }

        Ok(Self(segments))
    }

    /// Returns all path segments.
    #[must_use]
    pub fn segments(&self) -> &[PathSegment] {
        &self.0
    }

    /// Returns true when this path is root (empty).
    #[must_use]
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// Append a segment, returning the new path.
    #[must_use]
    pub fn join(mut self, seg: impl Into<PathSegment>) -> Self {
        self.0.push(seg.into());
        self
    }

    /// Returns the parent path, or `None` for root.
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        if self.0.is_empty() {
            None
        } else {
            let mut copy = self.clone();
            copy.0.pop();
            Some(copy)
        }
    }

    /// Returns true when this path starts with the given prefix.
    #[must_use]
    pub fn starts_with(&self, prefix: &Self) -> bool {
        self.0.len() >= prefix.0.len() && self.0[..prefix.0.len()] == prefix.0[..]
    }

    /// This path with the leading `from` replaced by `to`; a path outside
    /// `from` is unchanged.
    #[must_use]
    pub(crate) fn moved(&self, from: &Self, to: &Self) -> Self {
        if !self.starts_with(from) {
            return self.clone();
        }
        let mut segments = to.0.clone();
        segments.extend(self.0[from.0.len()..].iter().cloned());
        Self(segments)
    }

    /// Render this structural path as an RFC 6901 JSON Pointer.
    ///
    /// The root is the empty pointer, object keys are escaped per RFC 6901,
    /// and list indices become decimal path segments. This is the canonical
    /// representation for HTTP validation errors; [`Display`](fmt::Display)
    /// remains the human-oriented dotted notation.
    #[must_use]
    pub fn to_json_pointer(&self) -> String {
        let mut pointer = String::new();
        for segment in &self.0 {
            pointer.push('/');
            match segment {
                PathSegment::Key(key) => {
                    for character in key.as_str().chars() {
                        match character {
                            '~' => pointer.push_str("~0"),
                            '/' => pointer.push_str("~1"),
                            _ => pointer.push(character),
                        }
                    }
                },
                PathSegment::Index(index) => pointer.push_str(&index.to_string()),
            }
        }
        pointer
    }

    fn err(value: &str, msg: &'static str) -> ValidationError {
        ValidationError::builder("invalid_path")
            .at(Self::root())
            .message(msg)
            .param("path", value.to_owned())
            .build()
    }
}

impl Default for FieldPath {
    fn default() -> Self {
        Self::root()
    }
}

impl fmt::Display for FieldPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, seg) in self.0.iter().enumerate() {
            match seg {
                PathSegment::Key(_) if i > 0 => write!(f, ".{seg}")?,
                _ => write!(f, "{seg}")?,
            }
        }
        Ok(())
    }
}

impl FromStr for FieldPath {
    type Err = ValidationError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl From<FieldPath> for nebula_validator::foundation::FieldPath {
    fn from(path: FieldPath) -> Self {
        path.segments()
            .iter()
            .fold(Self::root(), |pointer, segment| match segment {
                PathSegment::Key(key) => pointer.push(key.as_str()),
                PathSegment::Index(index) => pointer.push(index.to_string()),
            })
    }
}

impl Serialize for FieldPath {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for FieldPath {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        // The root path `Display`s as the empty string; round-trip it back to
        // root here. (The public `parse` deliberately rejects `""` as a malformed
        // user-supplied path — that contract is separate from this wire seam.)
        if raw.is_empty() {
            return Ok(Self::root());
        }
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_dot_path() {
        let p = FieldPath::parse("user.email").unwrap();
        assert_eq!(p.to_string(), "user.email");
        assert_eq!(p.segments().len(), 2);
    }

    #[test]
    fn parses_array_index() {
        let p = FieldPath::parse("tags[3]").unwrap();
        assert_eq!(p.segments().len(), 2);
        match &p.segments()[1] {
            PathSegment::Index(i) => assert_eq!(*i, 3),
            _ => panic!("expected Index"),
        }
    }

    #[test]
    fn parses_nested() {
        let p = FieldPath::parse("a.b[0].c").unwrap();
        assert_eq!(p.segments().len(), 4);
        assert_eq!(p.to_string(), "a.b[0].c");
    }

    #[test]
    fn rejects_invalid_syntax() {
        for bad in [
            "", ".", "a.", ".a", "a[", "a[]", "a[x]", "a..b", "a[0]b", "a[0]b[1]",
        ] {
            assert!(FieldPath::parse(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn starts_with_works() {
        let a = FieldPath::parse("user.email").unwrap();
        let root = FieldPath::parse("user").unwrap();
        assert!(a.starts_with(&root));
        assert!(!root.starts_with(&a));
        assert!(a.starts_with(&a));
    }

    #[test]
    fn join_appends_segment() {
        let a = FieldPath::parse("user").unwrap();
        let b = a.join(PathSegment::Key(FieldKey::new("email").unwrap()));
        assert_eq!(b.to_string(), "user.email");
        let c = b.join(PathSegment::Index(0));
        assert_eq!(c.to_string(), "user.email[0]");
    }

    #[test]
    fn renders_rfc_6901_json_pointer() {
        assert_eq!(FieldPath::root().to_json_pointer(), "");
        let path = FieldPath::parse("users[2].api_key").unwrap();
        assert_eq!(path.to_json_pointer(), "/users/2/api_key");
    }

    #[test]
    fn parent_drops_last_segment() {
        let p = FieldPath::parse("a.b.c").unwrap();
        assert_eq!(p.parent().unwrap().to_string(), "a.b");
        assert!(FieldPath::root().parent().is_none());
    }

    #[test]
    fn root_path_serde_round_trips() {
        // The root path Displays as "" and must deserialize back to root — the
        // public `parse` rejects "", but the serde seam round-trips it.
        let root = FieldPath::root();
        let wire = serde_json::to_value(&root).expect("serialize");
        assert_eq!(wire, serde_json::Value::String(String::new()));
        let restored: FieldPath = serde_json::from_value(wire).expect("deserialize");
        assert!(restored.is_root());
        assert_eq!(restored, root);
    }

    #[test]
    fn nested_path_serde_round_trips() {
        let nested = FieldPath::parse("a.b[0].c").unwrap();
        let restored: FieldPath =
            serde_json::from_value(serde_json::to_value(&nested).unwrap()).unwrap();
        assert_eq!(restored, nested);
    }

    #[test]
    fn parses_index_leading_path() {
        // A top-level array target produces an index-first path (`root().join(idx)`).
        let p = FieldPath::parse("[0]").unwrap();
        assert_eq!(p.segments(), &[PathSegment::Index(0)]);
        assert_eq!(p.to_string(), "[0]");

        let nested = FieldPath::parse("[0].foo").unwrap();
        assert_eq!(
            nested.segments(),
            &[
                PathSegment::Index(0),
                PathSegment::Key(FieldKey::new("foo").unwrap())
            ]
        );
        assert_eq!(nested.to_string(), "[0].foo");
    }

    #[test]
    fn index_leading_path_serde_round_trips() {
        // Regression: an index-first path Displays as `[0]` and must deserialize
        // back (previously `parse` required a key before any bracket).
        let idx = FieldPath::root().join(PathSegment::Index(2));
        let restored: FieldPath =
            serde_json::from_value(serde_json::to_value(&idx).unwrap()).expect("round-trip");
        assert_eq!(restored, idx);
    }
}
