//! What a file field takes: its `accept` list, written as in an HTML file input.
//!
//! The name and the content type of a file are what its producer states. So a
//! file that passes as one of the [`FORMATS`] also has to begin like one.

use crate::{File, ValidationError};

/// Content type of a file whose type is not known.
const UNTYPED: &str = "application/octet-stream";

/// A format whose content is recognized by its first bytes.
struct Format {
    /// Content types, the registered one first.
    types: &'static [&'static str],
    extensions: &'static [&'static str],
    begins: fn(&[u8]) -> bool,
}

const FORMATS: &[Format] = &[
    Format {
        types: &["image/png"],
        extensions: &["png"],
        begins: |content| content.starts_with(b"\x89PNG\r\n\x1a\n"),
    },
    Format {
        types: &["image/jpeg", "image/jpg", "image/pjpeg"],
        extensions: &["jpg", "jpeg"],
        begins: |content| content.starts_with(b"\xff\xd8\xff"),
    },
    Format {
        types: &["image/gif"],
        extensions: &["gif"],
        begins: |content| content.starts_with(b"GIF87a") || content.starts_with(b"GIF89a"),
    },
    Format {
        types: &["image/webp"],
        extensions: &["webp"],
        begins: |content| content.starts_with(b"RIFF") && content.get(8..12) == Some(b"WEBP"),
    },
    Format {
        types: &["application/pdf"],
        extensions: &["pdf"],
        // Readers accept a header anywhere in the first 1024 bytes.
        begins: |content| content.windows(5).take(1024).any(|part| part == b"%PDF-"),
    },
    Format {
        types: &["application/zip", "application/x-zip-compressed"],
        extensions: &["zip"],
        begins: is_zip,
    },
    Format {
        types: &["application/gzip", "application/x-gzip"],
        extensions: &["gz", "tgz"],
        begins: |content| content.starts_with(b"\x1f\x8b"),
    },
    Format {
        types: &["application/vnd.openxmlformats-officedocument.wordprocessingml.document"],
        extensions: &["docx"],
        begins: is_office,
    },
    Format {
        types: &["application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"],
        extensions: &["xlsx"],
        begins: is_office,
    },
    Format {
        types: &["application/vnd.openxmlformats-officedocument.presentationml.presentation"],
        extensions: &["pptx"],
        begins: is_office,
    },
];

fn is_zip(content: &[u8]) -> bool {
    // The second one starts an empty archive.
    content.starts_with(b"PK\x03\x04") || content.starts_with(b"PK\x05\x06")
}

/// A document with a password is a compound file and not an archive.
fn is_office(content: &[u8]) -> bool {
    is_zip(content) || content.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1")
}

impl Format {
    fn by_type(mime_type: &str) -> Option<&'static Self> {
        FORMATS.iter().find(|format| format.has_type(mime_type))
    }

    fn by_extension(extension: &str) -> Option<&'static Self> {
        FORMATS.iter().find(|format| {
            format
                .extensions
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        })
    }

    fn has_type(&self, mime_type: &str) -> bool {
        self.types
            .iter()
            .any(|known| known.eq_ignore_ascii_case(mime_type))
    }

    /// The type of a file that states none.
    fn detect(name: &str, content: &[u8]) -> Option<&'static str> {
        let named = name
            .rsplit_once('.')
            .and_then(|(_, extension)| Self::by_extension(extension));
        named
            .into_iter()
            .chain(FORMATS)
            .find(|format| (format.begins)(content))
            .map(|format| format.types[0])
    }
}

/// One entry of an `accept` list.
enum Pattern<'a> {
    /// `*/*`
    Anything,
    /// `.pdf`, here without the dot.
    Extension(&'a str),
    /// `application/pdf`
    Type(&'a str),
    /// `image/*`, here without the `/*`.
    Family(&'a str),
}

impl<'a> Pattern<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let is_name = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&byte))
        };
        let text = text.trim();
        if let Some(extension) = text.strip_prefix('.') {
            return is_name(extension).then_some(Self::Extension(extension));
        }
        match text.split_once('/')? {
            ("*", "*") => Some(Self::Anything),
            (family, "*") if is_name(family) => Some(Self::Family(family)),
            (family, kind) if is_name(family) && is_name(kind) => Some(Self::Type(text)),
            _ => None,
        }
    }

    fn takes_type(&self, mime_type: &str) -> bool {
        match self {
            Self::Anything => true,
            Self::Extension(extension) => {
                Format::by_extension(extension).is_some_and(|format| format.has_type(mime_type))
            },
            Self::Type(wanted) => {
                wanted.eq_ignore_ascii_case(mime_type)
                    || Format::by_type(wanted).is_some_and(|format| format.has_type(mime_type))
            },
            Self::Family(wanted) => mime_type
                .split_once('/')
                .is_some_and(|(family, _)| family.eq_ignore_ascii_case(wanted)),
        }
    }

    /// The name has to say more than the extension: `.pdf` is a name without one.
    fn takes_name(&self, name: &str) -> bool {
        let Self::Extension(extension) = self else {
            return false;
        };
        name.len()
            .checked_sub(extension.len())
            .and_then(|start| name.split_at_checked(start))
            .is_some_and(|(stem, end)| {
                stem.len() > 1 && stem.ends_with('.') && end.eq_ignore_ascii_case(extension)
            })
    }
}

fn patterns(accept: &str) -> impl Iterator<Item = Option<Pattern<'_>>> {
    accept.split(',').map(Pattern::parse)
}

/// Whether every entry is an extension or a content type.
pub(crate) fn is_valid(accept: &str) -> bool {
    patterns(accept).all(|pattern| pattern.is_some())
}

/// Check that a field with this `accept` list takes the file.
///
/// Nobody has read the content behind a link, and a link need not end in a file
/// name. So a link is refused only for the type that it states.
pub(crate) fn check(accept: &str, file: &File) -> Result<(), ValidationError> {
    // Without parameters such as `; charset=utf-8`.
    let stated = file
        .mime_type()
        .and_then(|mime_type| mime_type.split(';').next())
        .map(str::trim)
        .filter(|mime_type| !mime_type.is_empty());
    let known = stated.filter(|mime_type| !mime_type.eq_ignore_ascii_case(UNTYPED));
    let mut accepted = patterns(accept).flatten();

    let Some(content) = file.bytes() else {
        let Some(known) = known else { return Ok(()) };
        let taken = accepted
            .any(|pattern| matches!(pattern, Pattern::Extension(_)) || pattern.takes_type(known));
        return if taken { Ok(()) } else { Err(refusal(accept)) };
    };

    let detected = known
        .or_else(|| Format::detect(file.name(), content))
        .unwrap_or(UNTYPED);
    let mut mislabelled = false;
    for pattern in accepted {
        let claimed = match &pattern {
            Pattern::Anything => return Ok(()),
            Pattern::Extension(extension) if pattern.takes_name(file.name()) => {
                Format::by_extension(extension)
            },
            _ => {
                let Some(mime_type) = [Some(detected), stated]
                    .into_iter()
                    .flatten()
                    .find(|mime_type| pattern.takes_type(mime_type))
                else {
                    continue;
                };
                Format::by_type(mime_type)
            },
        };
        if claimed.is_none_or(|format| (format.begins)(content)) {
            return Ok(());
        }
        mislabelled = true;
    }
    if mislabelled {
        return Err(ValidationError::builder("file.content")
            .message("the content is not of the type that the name or `mime_type` states")
            .build());
    }
    Err(refusal(accept))
}

fn refusal(accept: &str) -> ValidationError {
    ValidationError::builder("file.type")
        .param("accept", accept.to_owned())
        .message(format!("the field takes only files of type {accept}"))
        .build()
}

#[cfg(test)]
#[path = "file_accept_tests.rs"]
mod tests;
