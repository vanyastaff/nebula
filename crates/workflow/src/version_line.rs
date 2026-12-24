//! The versions of a component between which its promises hold.

use std::fmt;

use semver::Version;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// The versions of a component that keep each other's promises: one major
/// version, or before 1.0 one minor version.
///
/// It is written `1.x` or `0.4.x`. Neither the order of two versions nor a
/// pre-release tag matters: `1.2.0` and `2.0.0-beta` belong to the lines `1.x`
/// and `2.x`, and an older version of a line may stand in for a newer one after
/// a rollback of the server.
///
/// # Examples
///
/// ```
/// use nebula_workflow::VersionLine;
/// use semver::Version;
///
/// let line = VersionLine::of(&Version::new(1, 3, 0));
/// assert_eq!(line.to_string(), "1.x");
/// assert!(line.contains(&Version::new(1, 0, 7)));
/// assert!(!line.contains(&Version::new(2, 0, 0)));
/// assert!(!VersionLine::of(&Version::new(0, 4, 0)).contains(&Version::new(0, 5, 0)));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VersionLine {
    major: u64,
    /// Zero from 1.0 on, where every minor version is of the same line.
    minor: u64,
}

impl VersionLine {
    /// The line of the version `major.minor`.
    #[must_use]
    pub const fn new(major: u64, minor: u64) -> Self {
        Self {
            major,
            minor: if major == 0 { minor } else { 0 },
        }
    }

    /// The line that `version` belongs to.
    #[must_use]
    pub const fn of(version: &Version) -> Self {
        Self::new(version.major, version.minor)
    }

    /// Whether `version` belongs to this line.
    #[must_use]
    pub fn contains(self, version: &Version) -> bool {
        Self::of(version) == self
    }
}

impl fmt::Display for VersionLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.major > 0 {
            write!(f, "{}.x", self.major)
        } else {
            write!(f, "0.{}.x", self.minor)
        }
    }
}

impl Serialize for VersionLine {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for VersionLine {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let number = |text: &str| text.parse::<u64>().ok();
        let line = text.strip_suffix(".x").and_then(|line| {
            Some(match line.split_once('.') {
                None => Self::new(number(line)?, 0),
                Some((major, minor)) => Self::new(number(major)?, number(minor)?),
            })
        });
        // One text for each line, so that `1.2.x` or `01.x` cannot pass for `1.x`.
        line.filter(|line| line.to_string() == text)
            .ok_or_else(|| de::Error::custom("a version line is written `1.x` or `0.4.x`"))
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("1.3.0", "1.0.0", true)]
    #[case("1.0.0", "1.3.0", true)]
    #[case("1.0.0", "2.0.0", false)]
    #[case("0.4.1", "0.4.9", true)]
    #[case("0.4.1", "0.5.0", false)]
    #[case("0.0.3", "0.0.9", true)]
    #[case("0.1.0", "1.1.0", false)]
    #[case("2.0.0-beta.1", "2.1.0+build", true)]
    fn a_line_is_one_major_version_or_before_1_0_one_minor_version(
        #[case] left: Version,
        #[case] right: Version,
        #[case] same: bool,
    ) {
        assert_eq!(VersionLine::of(&left).contains(&right), same);
        assert_eq!(VersionLine::of(&right).contains(&left), same);
    }

    #[rstest]
    #[case(VersionLine::new(12, 7), r#""12.x""#)]
    #[case(VersionLine::new(0, 4), r#""0.4.x""#)]
    #[case(VersionLine::new(0, 0), r#""0.0.x""#)]
    fn a_line_is_one_text(#[case] line: VersionLine, #[case] text: &str) {
        assert_eq!(serde_json::to_string(&line).unwrap(), text);
        assert_eq!(serde_json::from_str::<VersionLine>(text).unwrap(), line);
    }

    #[rstest]
    #[case(r#""1.2.x""#)]
    #[case(r#""01.x""#)]
    #[case(r#""+1.x""#)]
    #[case(r#""0.x""#)]
    #[case(r#""1.0.0""#)]
    #[case(r#""x""#)]
    #[case("1")]
    fn no_other_text_is_a_line(#[case] text: &str) {
        assert!(serde_json::from_str::<VersionLine>(text).is_err());
    }
}
