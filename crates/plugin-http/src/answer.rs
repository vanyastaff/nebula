//! What `http.request` gives the next node.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use http::{HeaderMap, header};
use nebula_schema::{EnumSelect, Schema};
use nebula_sdk::integration::resource::http::Response;
use serde::Serialize;
use serde_json::Value;

/// How [`Answer::body`] is to be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, EnumSelect)]
#[serde(rename_all = "snake_case")]
pub enum BodyFormat {
    /// There is no body, and `body` is `null`.
    Empty,
    /// The body was JSON, and `body` is the document.
    Json,
    /// `body` is the text.
    Text,
    /// The body is not UTF-8, and `body` is its Base64.
    Base64,
}

/// Output of `http.request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Schema)]
pub struct Answer {
    /// The status code.
    #[property(display(label = "Status"))]
    pub status: u16,
    /// An object of the headers by lower-case name, the values of a repeated one
    /// joined with `, `. `Set-Cookie` is left out: the resource keeps no cookies, and
    /// a session secret does not belong in a run's output.
    #[property(display(label = "Headers"))]
    pub headers: Value,
    /// The body, as `body_format` says.
    #[property(display(label = "Body"))]
    pub body: Value,
    /// How to read `body`.
    #[field(label = "Body format", enum_select)]
    pub body_format: BodyFormat,
}

impl From<Response> for Answer {
    fn from(response: Response) -> Self {
        let (body, body_format) = read_body(response.headers(), response.body());
        Self {
            status: response.status().as_u16(),
            headers: read_headers(response.headers()),
            body,
            body_format,
        }
    }
}

fn read_headers(headers: &HeaderMap) -> Value {
    headers
        .keys()
        .filter(|name| **name != header::SET_COOKIE)
        .map(|name| {
            let values: Vec<_> = headers
                .get_all(name)
                .iter()
                .map(|value| String::from_utf8_lossy(value.as_bytes()))
                .collect();
            (name.as_str().to_owned(), Value::String(values.join(", ")))
        })
        .collect()
}

fn read_body(headers: &HeaderMap, body: &[u8]) -> (Value, BodyFormat) {
    if body.is_empty() {
        return (Value::Null, BodyFormat::Empty);
    }
    if says_json(headers)
        && let Ok(document) = serde_json::from_slice(body)
    {
        return (document, BodyFormat::Json);
    }
    match std::str::from_utf8(body) {
        Ok(text) => (Value::String(text.to_owned()), BodyFormat::Text),
        Err(_) => (Value::String(STANDARD.encode(body)), BodyFormat::Base64),
    }
}

/// Whether the content type is `application/json` or one of its `+json` kin.
fn says_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|essence| essence.trim().to_ascii_lowercase())
        .is_some_and(|essence| {
            essence
                .split_once('/')
                .is_some_and(|(_, subtype)| subtype == "json" || subtype.ends_with("+json"))
        })
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;
    use rstest::rstest;
    use serde_json::json;

    use super::*;

    fn with_type(content_type: &'static str) -> HeaderMap {
        HeaderMap::from_iter([(header::CONTENT_TYPE, HeaderValue::from_static(content_type))])
    }

    #[rstest]
    #[case::json("application/json", b"{\"id\":1}", json!({"id": 1}), BodyFormat::Json)]
    #[case::with_charset("Application/JSON; charset=utf-8", b"[1]", json!([1]), BodyFormat::Json)]
    #[case::problem("application/problem+json", b"{}", json!({}), BodyFormat::Json)]
    #[case::not_the_json_it_claims("application/json", b"oops", json!("oops"), BodyFormat::Text)]
    #[case::json_not_declared("text/plain", b"{}", json!("{}"), BodyFormat::Text)]
    #[case::bytes("image/png", b"\x89PNG", json!("iVBORw=="), BodyFormat::Base64)]
    #[case::nothing("application/json", b"", Value::Null, BodyFormat::Empty)]
    fn a_body_is_read_by_its_type_and_its_bytes(
        #[case] content_type: &'static str,
        #[case] body: &[u8],
        #[case] read: Value,
        #[case] format: BodyFormat,
    ) {
        assert_eq!(read_body(&with_type(content_type), body), (read, format));
    }

    #[test]
    fn repeated_headers_are_joined_and_cookies_left_out() {
        let mut headers = with_type("text/plain");
        headers.append("Link", HeaderValue::from_static("</a>; rel=next"));
        headers.append("link", HeaderValue::from_static("</b>; rel=last"));
        headers.append(header::SET_COOKIE, HeaderValue::from_static("session=1"));
        assert_eq!(
            read_headers(&headers),
            json!({"content-type": "text/plain", "link": "</a>; rel=next, </b>; rel=last"})
        );
    }
}
