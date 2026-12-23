//! The value of a file field: a name, a content type and the content itself or
//! a link to it.
//!
//! A file travels as a plain JSON object, so an expression can read its name and
//! a later step can hand it on without knowing what it is:
//!
//! ```json
//! {"$type": "file", "name": "report.pdf", "mime_type": "application/pdf", "size": 5, "data": "aGVsbG8="}
//! {"$type": "file", "name": "logo.png", "url": "https://example.com/logo.png"}
//! ```

use std::{borrow::Cow, fmt, sync::Arc};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{Error as _, MapAccess, Visitor, value::MapAccessDeserializer},
};
use serde_json::{Value, json};

use crate::{
    HasSchema, InputCodec, OutputCodec, Property, PropertyType, Schema, SchemaTypeBuilder,
    SchemaTypeUse, ValidSchema, ValidationError, ValidationReport, key::FieldKey,
};

/// Key that marks a JSON object as a value with its own type.
pub const FILE_TYPE_KEY: &str = "$type";

/// [`FILE_TYPE_KEY`] of a [`File`].
pub const FILE_TYPE: &str = "file";

/// Most content a [`File`] carries inside its value.
///
/// Base64 adds a third, so one file of this size still fits next to other data
/// in a value of [`MAX_VALUE_TEXT_BYTES`](crate::MAX_VALUE_TEXT_BYTES).
pub const MAX_INLINE_FILE_BYTES: usize = 512 * 1024;

/// Longest file name, the limit of common file systems.
const MAX_FILE_NAME_BYTES: usize = 255;

const DEFAULT_FILE_NAME: &str = "file";

/// Why a value is not a [`File`]. No message repeats the value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum FileError {
    /// The content does not fit in a value.
    #[error("file content is {actual} bytes; a value carries at most {limit}")]
    TooLarge {
        /// Content size in bytes.
        actual: usize,
        /// [`MAX_INLINE_FILE_BYTES`].
        limit: usize,
    },
    /// The name is empty, too long, or names a place and not a file.
    #[error("file name must be 1 to 255 bytes without path separators or control characters")]
    InvalidName,
    /// The link is not an absolute `http` or `https` URL.
    #[error("file URL must be an absolute http or https URL")]
    InvalidUrl,
    /// The content is not standard base64.
    #[error("file `data` must be standard base64")]
    InvalidData,
    /// The declared size disagrees with the content.
    #[error("file `size` does not match its `data`")]
    SizeMismatch,
    /// The value has another shape than a file or a link to one.
    #[error(
        "a file is an http(s) URL, or an object with `$type`, `name`, `mime_type`, `size` and either `data` or `url`"
    )]
    WrongShape,
    /// The object does not say that it is a file.
    #[error("a file object needs `\"$type\": \"file\"`")]
    NotAFile,
    /// The object has neither content nor link, or both.
    #[error("a file needs either `data` or `url`")]
    AmbiguousSource,
}

/// Where the content of a [`File`] is.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileSource {
    /// The value carries the content.
    Inline(Arc<[u8]>),
    /// The content is behind an `http` or `https` URL that nobody has read yet.
    Url(String),
}

/// Shows neither the content nor the link, which may be a signed URL.
impl fmt::Debug for FileSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inline(bytes) => write!(f, "Inline({} bytes)", bytes.len()),
            Self::Url(_) => f.write_str("Url(..)"),
        }
    }
}

/// A file as a step receives and returns it.
///
/// Use it as the type of a field in a derived schema, or return it inside an
/// action's output. A plain `http` or `https` URL string is also read as a file.
///
/// # Examples
///
/// ```
/// use nebula_schema::File;
///
/// let file = File::inline("hello.txt", b"hello".to_vec())?.with_mime_type("text/plain");
/// assert_eq!(file.name(), "hello.txt");
/// assert_eq!(file.bytes(), Some(b"hello".as_slice()));
///
/// let remote: File = serde_json::from_str("\"https://example.com/logo.png\"")?;
/// assert_eq!(remote.name(), "logo.png");
/// assert_eq!((remote.bytes(), remote.url()), (None, Some("https://example.com/logo.png")));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    name: String,
    mime_type: Option<String>,
    source: FileSource,
}

impl File {
    /// A file whose content travels inside the value.
    ///
    /// # Errors
    ///
    /// Returns [`FileError::TooLarge`] above [`MAX_INLINE_FILE_BYTES`] and
    /// [`FileError::InvalidName`] for a name with a path in it.
    pub fn inline(
        name: impl Into<String>,
        content: impl Into<Arc<[u8]>>,
    ) -> Result<Self, FileError> {
        let content = content.into();
        if content.len() > MAX_INLINE_FILE_BYTES {
            return Err(FileError::TooLarge {
                actual: content.len(),
                limit: MAX_INLINE_FILE_BYTES,
            });
        }
        Ok(Self {
            name: checked_name(name.into())?,
            mime_type: None,
            source: FileSource::Inline(content),
        })
    }

    /// A file behind a link, named after the last part of the link's path.
    ///
    /// Nothing is read: whoever needs the content fetches it.
    ///
    /// # Errors
    ///
    /// Returns [`FileError::InvalidUrl`] unless the link is an absolute `http`
    /// or `https` URL.
    pub fn from_url(url: impl Into<String>) -> Result<Self, FileError> {
        let url = url.into();
        let path = url_path(&url).ok_or(FileError::InvalidUrl)?;
        let name = path
            .rsplit('/')
            .next()
            .and_then(|last| checked_name(last.to_owned()).ok())
            .unwrap_or_else(|| DEFAULT_FILE_NAME.to_owned());
        Ok(Self {
            name,
            mime_type: None,
            source: FileSource::Url(url),
        })
    }

    /// Rename the file.
    ///
    /// # Errors
    ///
    /// Returns [`FileError::InvalidName`] for a name with a path in it.
    pub fn with_name(mut self, name: impl Into<String>) -> Result<Self, FileError> {
        self.name = checked_name(name.into())?;
        Ok(self)
    }

    /// State the content type.
    #[must_use]
    pub fn with_mime_type(mut self, mime_type: impl Into<String>) -> Self {
        self.mime_type = Some(mime_type.into());
        self
    }

    /// Check that a value reads as a file, without repeating the value in the
    /// error.
    pub(crate) fn check(value: &Value) -> Result<(), ValidationError> {
        let file = match value {
            Value::String(url) => Self::from_url(url.as_str()),
            Value::Object(_) => FileWire::deserialize(value)
                .map_err(|_| FileError::WrongShape)
                .and_then(Self::try_from),
            _ => Err(FileError::WrongShape),
        };
        file.map(drop).map_err(ValidationError::from)
    }

    /// File name without a path; safe to join to a directory.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Content type as the producer stated it; nobody checks it against the
    /// content.
    #[must_use]
    pub fn mime_type(&self) -> Option<&str> {
        self.mime_type.as_deref()
    }

    /// Content size in bytes, `None` while the content is behind a link.
    #[must_use]
    pub fn size(&self) -> Option<u64> {
        self.bytes().map(|bytes| bytes.len() as u64)
    }

    /// The link to the content, `None` when the value carries it.
    #[must_use]
    pub fn url(&self) -> Option<&str> {
        match &self.source {
            FileSource::Url(url) => Some(url),
            FileSource::Inline(_) => None,
        }
    }

    /// Where the content is.
    #[must_use]
    pub const fn source(&self) -> &FileSource {
        &self.source
    }

    /// The content, `None` while it is behind a link.
    #[must_use]
    pub fn bytes(&self) -> Option<&[u8]> {
        match &self.source {
            FileSource::Inline(bytes) => Some(bytes),
            FileSource::Url(_) => None,
        }
    }
}

fn checked_name(name: String) -> Result<String, FileError> {
    let acceptable = !name.is_empty()
        && name.len() <= MAX_FILE_NAME_BYTES
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|char| matches!(char, '/' | '\\') || char.is_control());
    if acceptable {
        Ok(name)
    } else {
        Err(FileError::InvalidName)
    }
}

/// The path of an absolute `http` or `https` URL, without query and fragment.
fn url_path(url: &str) -> Option<&str> {
    if url
        .chars()
        .any(|char| char.is_whitespace() || char.is_control())
    {
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let rest = rest.split(['?', '#']).next()?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority.rsplit('@').next()?;
    (!host.is_empty() && !host.starts_with(':')).then_some(path)
}

/// The JSON object of a file. Unknown keys are ignored.
#[derive(Serialize, Deserialize)]
struct FileWire<'a> {
    #[serde(rename = "$type", default)]
    kind: Cow<'a, str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mime_type: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<Cow<'a, str>>,
}

impl Serialize for File {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (data, url) = match &self.source {
            FileSource::Inline(bytes) => (Some(Cow::Owned(BASE64.encode(bytes))), None),
            FileSource::Url(url) => (None, Some(Cow::Borrowed(url.as_str()))),
        };
        FileWire {
            kind: Cow::Borrowed(FILE_TYPE),
            name: Some(Cow::Borrowed(&self.name)),
            mime_type: self.mime_type.as_deref().map(Cow::Borrowed),
            size: self.size(),
            data,
            url,
        }
        .serialize(serializer)
    }
}

impl TryFrom<FileWire<'_>> for File {
    type Error = FileError;

    fn try_from(wire: FileWire<'_>) -> Result<Self, FileError> {
        if wire.kind != FILE_TYPE {
            return Err(FileError::NotAFile);
        }
        let mut file = match (wire.data, wire.url) {
            (Some(data), None) => {
                let content = decoded(&data)?;
                if wire.size.is_some_and(|size| size != content.len() as u64) {
                    return Err(FileError::SizeMismatch);
                }
                Self::inline(DEFAULT_FILE_NAME, content)?
            },
            (None, Some(url)) => Self::from_url(url)?,
            _ => return Err(FileError::AmbiguousSource),
        };
        if let Some(name) = wire.name {
            file = file.with_name(name)?;
        }
        file.mime_type = wire.mime_type.map(Cow::into_owned);
        Ok(file)
    }
}

fn decoded(data: &str) -> Result<Vec<u8>, FileError> {
    // Refuse before decoding: the text alone shows that the content is too large.
    let least = (data.len() / 4 * 3).saturating_sub(2);
    if least > MAX_INLINE_FILE_BYTES {
        return Err(FileError::TooLarge {
            actual: least,
            limit: MAX_INLINE_FILE_BYTES,
        });
    }
    BASE64.decode(data).map_err(|_| FileError::InvalidData)
}

impl<'de> Deserialize<'de> for File {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FileVisitor;

        impl<'de> Visitor<'de> for FileVisitor {
            type Value = File;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a file object or an http(s) URL")
            }

            fn visit_str<E: serde::de::Error>(self, url: &str) -> Result<File, E> {
                File::from_url(url).map_err(E::custom)
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<File, A::Error> {
                FileWire::deserialize(MapAccessDeserializer::new(map))?
                    .try_into()
                    .map_err(A::Error::custom)
            }
        }

        deserializer.deserialize_any(FileVisitor)
    }
}

/// The keys an expression can read from a file. A member of a record is a file
/// field and not an object with these keys.
impl HasSchema for File {
    const IS_FILE: bool = true;

    fn schema() -> Result<ValidSchema, ValidationReport> {
        let key = |name: &str| FieldKey::new(name).map_err(ValidationReport::from);
        Schema::builder()
            .property(Property::string(key("name")?))
            .property(Property::string(key("mime_type")?))
            .property(Property::integer(key("size")?))
            .property(Property::string(key("data")?))
            .property(Property::string(key("url")?))
            .build()
    }
}

impl PropertyType for File {
    fn define_schema_type(
        builder: &mut SchemaTypeBuilder,
    ) -> Result<SchemaTypeUse, ValidationReport> {
        // The graph has no file kind, so it promises nothing about the value.
        builder.define::<Self>(|_| Ok(json!({"kind": "any"})))
    }
}
impl InputCodec for File {}
impl OutputCodec for File {}

impl From<FileError> for ValidationError {
    fn from(error: FileError) -> Self {
        Self::builder("type_mismatch")
            .param("expected", "file")
            .message(error.to_string())
            .build()
    }
}

#[cfg(test)]
#[path = "file_tests.rs"]
mod tests;
