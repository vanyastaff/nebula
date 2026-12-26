use serde::Deserialize;
use serde_json::json;

use super::ComponentRef;

#[test]
fn the_byte_form_keeps_both_parts() {
    for (id, of) in [("n2", "postgres.database"), ("", ""), ("логин", "a\u{0}b")] {
        let chosen = ComponentRef::new(id, of);
        assert_eq!(ComponentRef::from_bytes(&chosen.to_bytes()), Some(chosen));
    }
}

#[test]
fn bytes_without_a_border_or_with_broken_text_are_refused() {
    assert_eq!(ComponentRef::from_bytes(b"n2"), None);
    assert_eq!(ComponentRef::from_bytes(b"\xf0\xff\xf0"), None);
    assert_eq!(ComponentRef::from_bytes(b"a\xffb\xffc"), None);
}

#[derive(Debug, Deserialize)]
#[expect(dead_code, reason = "only decoding is under test")]
struct Flattened {
    #[serde(flatten)]
    inner: Inner,
}

#[derive(Debug, Deserialize)]
#[expect(dead_code, reason = "only decoding is under test")]
struct Inner {
    db: ComponentRef,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[expect(dead_code, reason = "only decoding is under test")]
enum Tagged {
    Login { db: ComponentRef },
}

#[test]
fn no_json_value_is_read_as_a_choice() {
    let bytes: Vec<u8> = ComponentRef::new("n2", "postgres.database").to_bytes();
    for value in [
        json!(null),
        json!("n2"),
        json!("n2\u{ff}postgres.database"),
        json!(["n2", "postgres.database"]),
        json!({"id": "n2", "of": "postgres.database"}),
        json!(bytes),
    ] {
        serde_json::from_value::<ComponentRef>(value.clone()).unwrap_err();
        serde_json::from_str::<ComponentRef>(&value.to_string()).unwrap_err();
        // Serde keeps these in a buffer first, and the buffer knows bytes.
        serde_json::from_value::<Flattened>(json!({"db": value})).unwrap_err();
        serde_json::from_value::<Tagged>(json!({"kind": "login", "db": value})).unwrap_err();
    }
}
