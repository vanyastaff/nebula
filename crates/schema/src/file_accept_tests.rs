use rstest::rstest;

use super::*;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n....";
const JPEG: &[u8] = b"\xff\xd8\xff\xe0....";
const PDF: &[u8] = b"%PDF-1.7 ....";
const ZIP: &[u8] = b"PK\x03\x04....";
const LOCKED_OFFICE: &[u8] = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1....";
const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

fn code(accept: &str, file: &File) -> Option<String> {
    check(accept, file)
        .err()
        .map(|error| error.code().to_owned())
}

fn inline(name: &str, mime_type: &str, content: &[u8]) -> File {
    let file = File::inline(name, content).unwrap();
    if mime_type.is_empty() {
        file
    } else {
        file.with_mime_type(mime_type)
    }
}

#[rstest]
#[case::extension(".pem", "client.pem", "", b"-----BEGIN")]
#[case::extension_in_another_case(".PEM", "client.Pem", "", b"-----BEGIN")]
#[case::double_extension(".tar.gz", "logs.tar.gz", "", b"\x1f\x8b....")]
#[case::type_of_one("application/pdf", "a", "application/pdf", PDF)]
#[case::type_with_parameters("text/csv", "a", "Text/CSV; charset=utf-8", b"a,b")]
#[case::family("image/*", "a", "image/png", PNG)]
#[case::one_of_several(".pem, application/pdf ,image/*", "a", "image/jpeg", JPEG)]
#[case::anything("*/*", "a.exe", "image/png", b"MZ")]
#[case::other_name_of_the_type("application/zip", "a", "application/x-zip-compressed", ZIP)]
#[case::extension_known_by_its_type(".pdf", "report", "application/pdf", PDF)]
#[case::detected_type("image/png", "a", "", PNG)]
#[case::detected_type_of_binary_data("image/png", "a", "application/octet-stream", PNG)]
#[case::binary_data_itself("application/octet-stream", "a", "application/octet-stream", PNG)]
#[case::unknown_content_is_binary_data("application/octet-stream", "a", "", b"??")]
#[case::archive_with_the_name_of_a_document(DOCX, "a.docx", "", ZIP)]
#[case::document_with_a_password(DOCX, "a.docx", DOCX, LOCKED_OFFICE)]
#[case::unknown_format_is_taken_at_its_word("image/bmp", "a", "image/bmp", b"??")]
fn takes(
    #[case] accept: &str,
    #[case] name: &str,
    #[case] mime_type: &str,
    #[case] content: &[u8],
) {
    assert!(is_valid(accept));
    assert_eq!(code(accept, &inline(name, mime_type, content)), None);
}

#[rstest]
#[case::extension(".pem", "photo.exe", "", b"MZ", "file.type")]
#[case::name_without_a_stem(".pem", ".pem", "", b"-----BEGIN", "file.type")]
#[case::extension_as_a_part_of_the_name(".pem", "apem", "", b"-----BEGIN", "file.type")]
#[case::another_type("application/pdf", "a.pdf", "image/png", PNG, "file.type")]
#[case::another_family("image/*", "a", "application/pdf", PDF, "file.type")]
#[case::unknown_type("application/pdf", "a", "", b"??", "file.type")]
#[case::name_says_more_than_the_content("application/pdf", "a.pdf", "", PNG, "file.type")]
#[case::false_type("image/png", "a.png", "image/png", b"MZ", "file.content")]
#[case::false_extension(".pdf", "a.pdf", "", b"MZ", "file.content")]
#[case::false_type_in_the_family("image/*", "a", "image/jpeg", PNG, "file.content")]
fn refuses(
    #[case] accept: &str,
    #[case] name: &str,
    #[case] mime_type: &str,
    #[case] content: &[u8],
    #[case] expected: &str,
) {
    assert_eq!(
        code(accept, &inline(name, mime_type, content)).as_deref(),
        Some(expected)
    );
}

/// The type of a file may match one entry falsely and another one truly.
#[test]
fn one_true_match_is_enough() {
    let file = inline("a.pdf", "image/png", PNG);
    assert_eq!(code(".pdf,image/png", &file), None);
    assert_eq!(code(".pdf", &file).as_deref(), Some("file.content"));
}

#[rstest]
#[case::no_type("image/png", None, None)]
#[case::no_real_type("image/png", Some("application/octet-stream"), None)]
#[case::stated_type("image/png", Some("image/png"), None)]
#[case::another_type("image/png", Some("text/html"), Some("file.type"))]
#[case::a_link_needs_no_file_name(".csv", Some("text/csv"), None)]
fn a_link_is_judged_only_by_its_stated_type(
    #[case] accept: &str,
    #[case] mime_type: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut file = File::from_url("https://example.com/download?id=5").unwrap();
    if let Some(mime_type) = mime_type {
        file = file.with_mime_type(mime_type);
    }
    assert_eq!(code(accept, &file).as_deref(), expected);
}

#[rstest]
#[case("")]
#[case("pem")]
#[case(".")]
#[case(".pem,")]
#[case("image")]
#[case("image/")]
#[case("*/png")]
#[case("image/p ng")]
#[case("text/csv; charset=utf-8")]
#[case(".pem;.crt")]
fn an_entry_is_an_extension_or_a_type(#[case] accept: &str) {
    assert!(!is_valid(accept));
}

/// The message reaches logs, so it shows the declaration and not the file.
#[test]
fn a_refusal_does_not_repeat_the_file() {
    for content in [PNG, b"MZ".as_slice()] {
        let file = inline("private-name.pdf", "image/png", content);
        let error = check("application/pdf,image/png,.pdf", &file)
            .err()
            .or_else(|| check("text/csv", &file).err())
            .unwrap();
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains("private-name"), "{shown}");
    }
}
