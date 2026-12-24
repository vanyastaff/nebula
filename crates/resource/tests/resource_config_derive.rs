//! Integration tests for `#[derive(ResourceConfig)]`.
//!
//! These tests exercise the emitted `ResourceConfig::fingerprint` implementation
//! via compilation + runtime assertions. They also cover the `validate` hook and
//! `skip_fingerprint` field attribute.

use nebula_resource::ResourceConfig;

// ── Unit struct ───────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, ResourceConfig)]
struct UnitCfg;

#[test]
fn unit_struct_fingerprint_is_zero() {
    assert_eq!(UnitCfg.fingerprint(), 0);
}

#[test]
fn unit_struct_identical_instances_equal_fingerprint() {
    assert_eq!(UnitCfg.fingerprint(), UnitCfg.fingerprint());
}

#[test]
fn unit_struct_schema_matches_serde_null_wire() {
    let wire = serde_json::to_value(UnitCfg).unwrap();
    assert_eq!(wire, serde_json::Value::Null);
    let schema = nebula_schema::schema_of::<UnitCfg>().unwrap();
    let resolved = schema
        .validate(nebula_schema::AuthoredValue::from_data(wire).unwrap())
        .unwrap()
        .resolve_data()
        .unwrap();
    assert_eq!(resolved.into_typed::<UnitCfg>().unwrap(), UnitCfg);

    let report = schema
        .validate(nebula_schema::AuthoredValue::from_data(serde_json::json!({})).unwrap())
        .unwrap_err();
    assert!(
        report
            .errors()
            .any(|error| { error.code() == "type_mismatch" && error.path().as_str().is_empty() })
    );
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, ResourceConfig)]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "serde object-wire fixture must remain distinct from unit null"
)]
struct EmptyRecordCfg {}

#[test]
fn empty_braced_struct_schema_matches_serde_object_wire() {
    let wire = serde_json::to_value(EmptyRecordCfg {}).unwrap();
    assert_eq!(wire, serde_json::json!({}));
    let schema = nebula_schema::schema_of::<EmptyRecordCfg>().unwrap();
    let resolved = schema
        .validate(nebula_schema::AuthoredValue::from_data(wire).unwrap())
        .unwrap()
        .resolve_data()
        .unwrap();
    assert_eq!(
        resolved.into_typed::<EmptyRecordCfg>().unwrap(),
        EmptyRecordCfg {}
    );

    let report = schema
        .validate(nebula_schema::AuthoredValue::from_data(serde_json::Value::Null).unwrap())
        .unwrap_err();
    assert!(
        report
            .errors()
            .any(|error| { error.code() == "type_mismatch" && error.path().as_str().is_empty() })
    );
}

// ── Named-field struct ────────────────────────────────────────────────────────

#[derive(Clone, ResourceConfig, serde::Serialize, serde::Deserialize, nebula_schema::Schema)]
#[config(schema = external)]
struct NamedCfg {
    host: String,
    port: u16,
}

#[test]
fn named_config_schema_rejects_wrong_field_types_before_decoding() {
    let schema = nebula_schema::schema_of::<NamedCfg>().unwrap();
    let report = schema
        .validate(
            nebula_schema::AuthoredValue::from_data(serde_json::json!({
                "host": "localhost", "port": "not-a-port"
            }))
            .unwrap(),
        )
        .unwrap_err();
    assert!(
        report
            .errors()
            .any(|error| { error.code() == "type_mismatch" && error.path().as_str() == "/port" })
    );
}

#[test]
fn named_struct_identical_instances_equal_fingerprint() {
    let a = NamedCfg {
        host: "localhost".into(),
        port: 5432,
    };
    let b = NamedCfg {
        host: "localhost".into(),
        port: 5432,
    };
    assert_eq!(
        a.fingerprint(),
        b.fingerprint(),
        "identical configs must produce equal fingerprints"
    );
}

#[test]
fn named_struct_differing_field_produces_different_fingerprint() {
    let a = NamedCfg {
        host: "host-a".into(),
        port: 5432,
    };
    let b = NamedCfg {
        host: "host-b".into(),
        port: 5432,
    };
    assert_ne!(
        a.fingerprint(),
        b.fingerprint(),
        "configs differing in `host` must have different fingerprints"
    );
}

#[test]
fn named_struct_differing_port_produces_different_fingerprint() {
    let a = NamedCfg {
        host: "localhost".into(),
        port: 5432,
    };
    let b = NamedCfg {
        host: "localhost".into(),
        port: 5433,
    };
    assert_ne!(
        a.fingerprint(),
        b.fingerprint(),
        "configs differing in `port` must have different fingerprints"
    );
}

#[test]
fn named_struct_fingerprint_nonzero_for_nonempty_fields() {
    let cfg = NamedCfg {
        host: "localhost".into(),
        port: 5432,
    };
    // With non-empty fields the fingerprint is very unlikely to hash to 0;
    // this assertion guards against a regression where the body returns a
    // literal 0 for structs with fields.
    assert_ne!(
        cfg.fingerprint(),
        0,
        "non-empty named config must not return 0"
    );
}

// ── skip_fingerprint field ────────────────────────────────────────────────────

#[derive(Clone, ResourceConfig, nebula_schema::Schema)]
#[config(schema = external)]
struct SkipFieldCfg {
    /// Included in fingerprint.
    endpoint: String,
    /// Excluded from fingerprint — changing this alone must not trigger hot-reload.
    // guard-justified: the field is under test precisely for being skipped by
    // the fingerprint fold; it is set but never read, which is the point.
    #[expect(
        dead_code,
        reason = "exercised via skip_fingerprint, intentionally never read"
    )]
    #[config(skip_fingerprint)]
    debug_label: String,
}

#[test]
fn skip_fingerprint_field_ignored_in_hash() {
    let a = SkipFieldCfg {
        endpoint: "https://api.example.com".into(),
        debug_label: "label-a".into(),
    };
    let b = SkipFieldCfg {
        endpoint: "https://api.example.com".into(),
        debug_label: "label-b".into(),
    };
    assert_eq!(
        a.fingerprint(),
        b.fingerprint(),
        "changing only a skip_fingerprint field must not affect the fingerprint"
    );
}

#[test]
fn skip_fingerprint_included_field_still_differs() {
    let a = SkipFieldCfg {
        endpoint: "https://api-a.example.com".into(),
        debug_label: "same".into(),
    };
    let b = SkipFieldCfg {
        endpoint: "https://api-b.example.com".into(),
        debug_label: "same".into(),
    };
    assert_ne!(
        a.fingerprint(),
        b.fingerprint(),
        "changing the non-skipped field must still change the fingerprint"
    );
}

// ── validate hook ─────────────────────────────────────────────────────────────

fn validate_url_cfg(cfg: &UrlCfg) -> Result<(), nebula_resource::Error> {
    if cfg.url.is_empty() {
        Err(nebula_resource::Error::permanent("url must not be empty"))
    } else {
        Ok(())
    }
}

#[derive(Clone, ResourceConfig, nebula_schema::Schema)]
#[config(validate = validate_url_cfg, schema = external)]
struct UrlCfg {
    url: String,
}

fn hosts_of_cfg(cfg: &HostsCfg, slot: &str) -> Option<Vec<String>> {
    (slot == "api").then(|| vec![cfg.host.clone()])
}

#[derive(ResourceConfig, nebula_schema::Schema, Clone)]
#[config(credential_hosts = hosts_of_cfg, schema = external)]
struct HostsCfg {
    host: String,
}

#[test]
fn credential_hosts_hook_answers_for_each_slot() {
    let cfg = HostsCfg {
        host: "api.example.com".to_owned(),
    };
    assert_eq!(
        cfg.credential_hosts("api"),
        Some(vec!["api.example.com".to_owned()])
    );
    assert_eq!(cfg.credential_hosts("proxy"), None);
}

#[test]
fn a_config_without_the_hook_does_not_say_where_credentials_go() {
    let cfg = UrlCfg {
        url: "https://api.example.com".to_owned(),
    };
    assert_eq!(cfg.credential_hosts("api"), None);
}

#[test]
fn validate_hook_returns_ok_for_valid_config() {
    let cfg = UrlCfg {
        url: "https://example.com".into(),
    };
    assert!(cfg.validate().is_ok());
}

#[test]
fn validate_hook_returns_err_for_invalid_config() {
    let cfg = UrlCfg { url: String::new() };
    let err = cfg.validate().unwrap_err();
    assert!(
        matches!(err.kind(), nebula_resource::error::ErrorKind::Permanent),
        "empty url should produce a Permanent error"
    );
}

// ── Tuple struct ──────────────────────────────────────────────────────────────

#[derive(Clone, ResourceConfig)]
#[config(schema = external)]
struct TupleCfg(String, u32);

// This fixture exercises tuple fingerprinting only. Positional array roots are
// not part of RootShape, so schema admission must fail rather than claim a record.
impl nebula_schema::HasSchema for TupleCfg {
    fn schema() -> Result<nebula_schema::ValidSchema, nebula_schema::ValidationReport> {
        Err(
            nebula_schema::ValidationError::builder("schema.unsupported_tuple_root")
                .message("positional tuple configuration has no supported root schema")
                .build()
                .into(),
        )
    }
}

#[test]
fn tuple_config_does_not_publish_an_incorrect_record_schema() {
    let report = nebula_schema::schema_of::<TupleCfg>().unwrap_err();
    assert!(
        report
            .errors()
            .any(|error| error.code() == "schema.unsupported_tuple_root")
    );
}

#[test]
fn tuple_struct_identical_instances_equal_fingerprint() {
    let a = TupleCfg("a".into(), 1);
    let b = TupleCfg("a".into(), 1);
    assert_eq!(a.fingerprint(), b.fingerprint());
}

#[test]
fn tuple_struct_different_first_field_differs() {
    let a = TupleCfg("a".into(), 1);
    let b = TupleCfg("b".into(), 1);
    assert_ne!(a.fingerprint(), b.fingerprint());
}

// ── Stable fingerprint: golden vectors ───────────────────────────────────────
//
// The fingerprint is durable: the effect journal binds recorded effects to it.
// These vectors pin the exact bytes, computed independently of this crate as
// the first eight bytes (big-endian) of
// `SHA-256("nebula-resource/config-fingerprint/v1" || 0x00 || canonical JSON)`,
// e.g. `printf 'nebula-resource/config-fingerprint/v1\0{...}' | sha256sum`.
// A change of the encoding must fail here and ship as a new domain version.

#[derive(Clone, ResourceConfig, nebula_schema::Schema)]
#[config(schema = external)]
struct GoldenPgCfg {
    url: String,
    max_conns: u32,
    #[config(skip_fingerprint)]
    label: String,
}

/// The same fields as [`GoldenPgCfg`], declared in the opposite order.
#[derive(Clone, ResourceConfig, nebula_schema::Schema)]
#[config(schema = external)]
struct ReorderedPgCfg {
    max_conns: u32,
    url: String,
}

#[test]
fn derived_fingerprint_matches_its_golden_vector() {
    // `{"max_conns":8,"url":"postgres://db"}`
    let cfg = GoldenPgCfg {
        url: "postgres://db".into(),
        max_conns: 8,
        label: "ignored".into(),
    };
    assert_eq!(cfg.fingerprint(), 0xef89_6f97_85cb_04dd);
    assert_eq!(
        cfg.fingerprint(),
        nebula_resource::ConfigFingerprint::new()
            .field("url", &cfg.url)
            .field("max_conns", &cfg.max_conns)
            .finish(),
        "the derive and a hand-written ConfigFingerprint agree"
    );
    assert!(cfg.validate().is_ok());
    assert!(cfg.label.starts_with("ignored"));
}

#[test]
fn field_declaration_order_does_not_change_the_fingerprint() {
    let declared = GoldenPgCfg {
        url: "postgres://db".into(),
        max_conns: 8,
        label: String::new(),
    };
    let reordered = ReorderedPgCfg {
        max_conns: 8,
        url: "postgres://db".into(),
    };
    assert_eq!(declared.fingerprint(), reordered.fingerprint());
}

#[derive(Clone, ResourceConfig)]
#[config(schema = external)]
struct RichCfg {
    r#type: String,
    tags: std::collections::HashMap<String, u32>,
    timeout: Option<u64>,
    enabled: bool,
}

// Only the fingerprint is under test here.
nebula_resource::impl_empty_has_schema!(RichCfg);

fn rich(tags: &[(&str, u32)]) -> RichCfg {
    let mut map = std::collections::HashMap::new();
    for (key, value) in tags {
        map.insert((*key).to_owned(), *value);
    }
    RichCfg {
        r#type: "pg".into(),
        tags: map,
        timeout: None,
        enabled: true,
    }
}

#[test]
fn nested_map_fingerprint_matches_its_golden_vector_in_any_order() {
    // `{"enabled":true,"tags":{"a":1,"b":2},"timeout":null,"type":"pg"}`
    let golden = 0xa06b_1630_1b1a_5672;
    assert_eq!(rich(&[("a", 1), ("b", 2)]).fingerprint(), golden);
    assert_eq!(rich(&[("b", 2), ("a", 1)]).fingerprint(), golden);
    // Rebuilt from scratch many times, each map with a fresh random hasher seed.
    for _ in 0..16 {
        assert_eq!(rich(&[("b", 2), ("a", 1)]).fingerprint(), golden);
    }
    assert_ne!(rich(&[("a", 1), ("b", 3)]).fingerprint(), golden);
    let mut timed = rich(&[("a", 1), ("b", 2)]);
    timed.timeout = Some(30);
    assert_ne!(timed.fingerprint(), golden);
}

#[test]
fn tuple_fingerprint_matches_its_golden_vector() {
    // `{"0":"a","1":1}`
    assert_eq!(TupleCfg("a".into(), 1).fingerprint(), 0x340b_86ea_a39a_2bab);
}

/// A field whose `Serialize` impl fails has no stable fingerprint.
#[derive(Clone)]
struct Unencodable;

impl serde::Serialize for Unencodable {
    fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("unencodable"))
    }
}

/// Not serializable at all: allowed only because it is skipped.
#[derive(Clone)]
struct NotSerialize;

#[derive(Clone, ResourceConfig)]
#[config(schema = external)]
struct UnencodableCfg {
    endpoint: String,
    broken: Unencodable,
    #[config(skip_fingerprint)]
    opaque: NotSerialize,
}

nebula_resource::impl_empty_has_schema!(UnencodableCfg);

#[test]
fn a_config_without_a_stable_fingerprint_is_refused_by_validate() {
    let cfg = UnencodableCfg {
        endpoint: "https://api.example.com".into(),
        broken: Unencodable,
        opaque: NotSerialize,
    };
    let error = cfg.validate().unwrap_err();
    assert!(matches!(
        error.kind(),
        nebula_resource::error::ErrorKind::Permanent
    ));
    // `SHA-256("nebula-resource/config-fingerprint/v1/unencodable")`: the one
    // value every unencodable config shares — never admitted, by `validate`.
    assert_eq!(cfg.fingerprint(), 0xdb2b_8946_e87e_08ab);
    let _ = (&cfg.broken, &cfg.opaque);
}

// ── Hash-ordered sets ────────────────────────────────────────────────────────
//
// A fingerprinted `HashSet` field is a compile error (see
// `tests/probes/config_unordered_set_field.rs`): it serializes as an array in
// per-process hash order. A `HashMap` serializes as an object whose keys the
// canonical encoding sorts, so it is accepted and stable; a skipped set is
// accepted and ignored.

#[derive(Clone, ResourceConfig)]
#[config(schema = external)]
struct MapAndSkippedSetCfg {
    headers: std::collections::HashMap<String, String>,
    #[config(skip_fingerprint)]
    labels: std::collections::HashSet<String>,
}

nebula_resource::impl_empty_has_schema!(MapAndSkippedSetCfg);

fn map_cfg(order: &[usize], labels: &[&str]) -> MapAndSkippedSetCfg {
    let pairs = [("accept", "json"), ("x-region", "eu"), ("x-tenant", "a")];
    let mut headers = std::collections::HashMap::new();
    for index in order {
        let (key, value) = pairs[*index];
        headers.insert(key.to_owned(), value.to_owned());
    }
    MapAndSkippedSetCfg {
        headers,
        labels: labels.iter().map(|label| (*label).to_owned()).collect(),
    }
}

#[test]
fn a_hash_map_field_is_accepted_and_stable() {
    // `{"headers":{"accept":"json","x-region":"eu","x-tenant":"a"}}`
    let golden = 0x78d2_b6f4_5eca_2110;
    for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
        for _ in 0..8 {
            let cfg = map_cfg(&order, &["b", "a", "c"]);
            assert!(cfg.validate().is_ok());
            assert_eq!(cfg.fingerprint(), golden, "insertion order {order:?}");
        }
    }
    assert_eq!(
        map_cfg(&[0, 1, 2], &[]).fingerprint(),
        golden,
        "skipped set"
    );
    assert!(map_cfg(&[0, 1, 2], &["x"]).labels.contains("x"));
}

#[derive(Clone, ResourceConfig)]
#[config(schema = external)]
struct FloatCfg {
    ratio: f64,
}

nebula_resource::impl_empty_has_schema!(FloatCfg);

#[test]
fn a_non_finite_float_config_is_refused_by_validate() {
    for ratio in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let error = FloatCfg { ratio }.validate().unwrap_err();
        assert!(matches!(
            error.kind(),
            nebula_resource::error::ErrorKind::Permanent
        ));
    }
    assert!(FloatCfg { ratio: 0.5 }.validate().is_ok());
    assert_ne!(
        FloatCfg { ratio: 0.5 }.fingerprint(),
        FloatCfg { ratio: 0.25 }.fingerprint()
    );
}
