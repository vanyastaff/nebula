use rstest::rstest;
use serde_json::{Value, json};

use super::*;

fn read(value: Value) -> Result<File, String> {
    serde_json::from_value(value).map_err(|error| error.to_string())
}

#[test]
fn inline_file_round_trips_through_its_object() {
    let file = File::inline("report.pdf", b"hello".to_vec())
        .unwrap()
        .with_mime_type("application/pdf");
    let wire = serde_json::to_value(&file).unwrap();

    assert_eq!(
        wire,
        json!({
            "$type": "file",
            "name": "report.pdf",
            "mime_type": "application/pdf",
            "size": 5,
            "data": "aGVsbG8="
        })
    );
    assert_eq!(read(wire).unwrap(), file);
}

#[test]
fn linked_file_has_a_name_but_no_content() {
    let file = File::from_url("https://example.com/files/logo.png?sig=1#top").unwrap();

    assert_eq!(file.name(), "logo.png");
    assert_eq!((file.size(), file.bytes()), (None, None));
    assert_eq!(
        serde_json::to_value(&file).unwrap(),
        json!({
            "$type": "file",
            "name": "logo.png",
            "url": "https://example.com/files/logo.png?sig=1#top"
        })
    );
    assert_eq!(
        read(json!("https://example.com/files/logo.png?sig=1#top")).unwrap(),
        file
    );
}

#[rstest]
#[case::no_path("https://example.com")]
#[case::only_query("https://example.com?a=b/c.png")]
#[case::folder("https://example.com/files/")]
#[case::dots("https://example.com/files/..")]
fn link_without_a_file_name_gets_a_plain_one(#[case] url: &str) {
    assert_eq!(File::from_url(url).unwrap().name(), "file");
}

#[rstest]
#[case::port("http://localhost:8080/a.txt")]
#[case::highest_port("http://localhost:65535/a.txt")]
#[case::empty_port("http://localhost:/a.txt")]
#[case::ipv6("http://[::1]:8080/a.txt")]
#[case::user("https://user:secret@example.com/files/a.txt")]
#[case::upper_case("HTTPS://EXAMPLE.COM/a.txt")]
#[case::unicode("https://пример.рф/a.txt?q=я#top")]
fn the_name_is_the_last_part_of_the_path(#[case] url: &str) {
    assert_eq!(File::from_url(url).unwrap().name(), "a.txt");
}

#[test]
fn a_long_name_counts_characters() {
    let name = "а".repeat(255);
    assert_eq!(File::inline(&*name, Vec::new()).unwrap().name(), name);
}

#[rstest]
#[case::path("/etc/passwd")]
#[case::relative("report.pdf")]
#[case::local("file:///etc/passwd")]
#[case::data("data:text/plain,hi")]
#[case::no_host("https:///report.pdf")]
#[case::only_port("https://:80/report.pdf")]
#[case::only_user("https://user@/report.pdf")]
#[case::space("https://example.com/a b")]
#[case::port_with_letters("https://example.com:bad/report.pdf")]
#[case::port_out_of_range("https://example.com:65536/report.pdf")]
#[case::two_ports("https://example.com:80:80/report.pdf")]
#[case::open_bracket("https://[::1/report.pdf")]
#[case::empty("")]
fn only_absolute_http_links_are_files(#[case] url: &str) {
    assert_eq!(File::from_url(url), Err(FileError::InvalidUrl));
}

#[rstest]
#[case::empty("")]
#[case::parent("..")]
#[case::here(".")]
#[case::unix("../../etc/passwd")]
#[case::windows(r"..\boot.ini")]
#[case::control("a\nb")]
#[case::nul("a\0.txt")]
#[case::long(&"а".repeat(256))]
fn a_name_never_carries_a_path(#[case] name: &str) {
    assert_eq!(File::inline(name, Vec::new()), Err(FileError::InvalidName));
    assert!(read(json!({"$type": "file", "name": name, "data": ""})).is_err());
}

#[test]
fn content_above_the_limit_is_refused_on_both_sides() {
    let limit = vec![0_u8; MAX_INLINE_FILE_BYTES];
    let wire = serde_json::to_value(File::inline("a", limit).unwrap()).unwrap();
    assert!(read(wire).is_ok());

    let over = vec![0_u8; MAX_INLINE_FILE_BYTES + 1];
    let error = FileError::TooLarge {
        actual: MAX_INLINE_FILE_BYTES + 1,
        limit: MAX_INLINE_FILE_BYTES,
    };
    assert_eq!(File::inline("a", over.clone()), Err(error.clone()));
    assert_eq!(
        read(json!({"$type": "file", "data": BASE64.encode(over)})).unwrap_err(),
        error.to_string()
    );
}

#[rstest]
#[case::unmarked(json!({"name": "a", "data": ""}), FileError::NotAFile)]
#[case::other_type(json!({"$type": "image", "data": ""}), FileError::NotAFile)]
#[case::nothing(json!({"$type": "file", "name": "a"}), FileError::AmbiguousSource)]
#[case::both(json!({"$type": "file", "data": "", "url": "https://a.b/c"}), FileError::AmbiguousSource)]
#[case::not_base64(json!({"$type": "file", "data": "%%%"}), FileError::InvalidData)]
#[case::wrong_size(json!({"$type": "file", "size": 9, "data": "aGVsbG8="}), FileError::SizeMismatch)]
#[case::local_link(json!({"$type": "file", "url": "file:///etc/passwd"}), FileError::InvalidUrl)]
fn malformed_objects_say_what_is_wrong(#[case] value: Value, #[case] expected: FileError) {
    assert_eq!(read(value.clone()).unwrap_err(), expected.to_string());
    assert_eq!(
        File::check(&value).unwrap_err().to_string(),
        ValidationError::from(expected).to_string()
    );
}

#[test]
fn neither_debug_nor_a_refusal_shows_the_content_or_the_link() {
    let inline = File::inline("a.txt", b"canary".to_vec()).unwrap();
    let linked = File::from_url("https://example.com/a?token=canary").unwrap();
    let encoded = BASE64.encode("canary");
    for shown in [format!("{inline:?}"), format!("{linked:?}")] {
        assert!(
            !shown.contains("canary") && !shown.contains(&encoded),
            "{shown}"
        );
        assert!(!shown.contains("99, 97, 110"), "{shown}");
    }
    for value in [
        json!("canary"),
        json!({"$type": "file", "data": {"canary": 1}}),
        json!(["canary"]),
    ] {
        let error = File::check(&value).unwrap_err();
        assert!(!format!("{error} {error:?}").contains("canary"));
    }
}
