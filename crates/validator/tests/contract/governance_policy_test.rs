use std::collections::HashSet;

use nebula_validator::foundation::error::codes;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct ErrorRegistry {
    version: String,
    artifact: String,
    error_codes: Vec<RegistryCode>,
    categories: Vec<RegistryCategory>,
    change_policy: ChangePolicy,
}

#[derive(Debug, Deserialize)]
struct RegistryCode {
    code: String,
    meaning: String,
    stability: String,
    #[expect(dead_code, reason = "deserialized for schema completeness")]
    source: String,
}

#[derive(Debug, Deserialize)]
struct RegistryCategory {
    name: String,
    owner: String,
    cross_crate_contract: bool,
}

#[derive(Debug, Deserialize)]
struct ChangePolicy {
    minor_rule: String,
    major_rule: String,
    migration_authority: String,
}

fn load_error_registry() -> ErrorRegistry {
    let raw = include_str!("../fixtures/compat/error_registry_v1.json");
    serde_json::from_str(raw).expect("error registry JSON must be valid")
}

#[test]
fn registry_has_required_metadata_and_policy() {
    let registry = load_error_registry();
    assert_eq!(registry.version, "1.6.0");
    assert_eq!(registry.artifact, "validator_error_registry");
    assert_eq!(registry.change_policy.minor_rule, "additive_only");
    assert_eq!(
        registry.change_policy.major_rule,
        "semantic_change_or_removal_requires_migration_mapping"
    );
    assert_eq!(
        registry.change_policy.migration_authority,
        "crates/validator/docs/migration.md"
    );
}

/// The registry's migration authority must name a file that exists.
///
/// A path string that no longer resolves is worse than a missing entry: the
/// governance policy silently points at nothing.
#[test]
fn migration_authority_file_exists() {
    let registry = load_error_registry();
    let authority = &registry.change_policy.migration_authority;
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join(authority);
    assert!(
        path.is_file(),
        "registry migration_authority does not resolve to a file: {authority}"
    );
}

#[test]
fn registry_contains_all_canonical_error_codes() {
    let registry = load_error_registry();
    let actual: HashSet<&str> = registry
        .error_codes
        .iter()
        .map(|entry| entry.code.as_str())
        .collect();

    // Foundation constants
    let expected = [
        codes::REQUIRED,
        codes::MIN_LENGTH,
        codes::MAX_LENGTH,
        codes::INVALID_FORMAT,
        codes::TYPE_MISMATCH,
        codes::OUT_OF_RANGE,
        codes::EXACT_LENGTH,
        codes::LENGTH_RANGE,
        codes::CUSTOM,
        // Boolean validators
        "is_true",
        "is_false",
        // Length validators
        "not_empty",
        "invalid_range",
        "max_bytes",
        // Pattern validators
        "contains",
        "starts_with",
        "ends_with",
        "alphanumeric",
        "alphabetic",
        "numeric",
        "lowercase",
        "uppercase",
        // Range validators
        "min",
        "max",
        "greater_than",
        "less_than",
        "exclusive_range",
        // Size validators
        "min_size",
        "max_size",
        "exact_size",
        "size_range",
        "not_empty_collection",
        // Network validators
        "ipv4",
        "ipv6",
        "ip_addr",
        "hostname",
        // Temporal validators
        "date",
        "time",
        "datetime",
        "uuid",
        // Combinator codes
        "or_failed",
        "any_of_failed",
        "all_failed",
        "any_failed",
        "not_failed",
        "each_failed",
        "multiple_field_errors",
        "one_of",
        // Relations between fields
        "at_least_one",
        "exactly_one",
        "at_most_one",
        "before",
        "ordered",
        "path_not_found",
        "validation_errors",
    ];

    for code in expected {
        assert!(
            actual.contains(code),
            "registry missing canonical code: {code}"
        );
    }
}

#[test]
fn registry_has_no_duplicate_codes_or_categories() {
    let registry = load_error_registry();

    let mut codes_seen = HashSet::new();
    for entry in &registry.error_codes {
        assert!(
            !entry.code.is_empty() && !entry.meaning.is_empty() && !entry.stability.is_empty(),
            "registry code entries must be non-empty"
        );
        assert!(
            codes_seen.insert(entry.code.as_str()),
            "duplicate error code found: {}",
            entry.code
        );
    }

    let mut categories_seen = HashSet::new();
    for category in &registry.categories {
        assert!(
            !category.name.is_empty() && !category.owner.is_empty(),
            "registry category entries must be non-empty"
        );
        assert!(
            category.cross_crate_contract,
            "all v1 categories must be marked as cross-crate contract"
        );
        assert!(
            categories_seen.insert(category.name.as_str()),
            "duplicate category found: {}",
            category.name
        );
    }
}

#[test]
fn registry_stability_values_are_valid() {
    let registry = load_error_registry();
    let allowed = ["stable", "deprecated"];

    for entry in &registry.error_codes {
        assert!(
            allowed.contains(&entry.stability.as_str()),
            "error code '{}' has invalid stability '{}'; allowed: {:?}",
            entry.code,
            entry.stability,
            allowed
        );
    }
}

#[test]
fn registry_version_follows_semver() {
    let registry = load_error_registry();
    let parts: Vec<&str> = registry.version.split('.').collect();
    assert_eq!(
        parts.len(),
        3,
        "registry version must be semver: {}",
        registry.version
    );
    for part in &parts {
        assert!(
            part.parse::<u32>().is_ok(),
            "registry version segment '{part}' is not a valid number"
        );
    }
}

/// Every error code the library emits must be registered.
///
/// The registry is the stability contract; a code that ships without an entry
/// cannot be governed at all. This scans the crate sources rather than
/// comparing the registry against a hand-maintained list, which is what the
/// check above does and why `one_of` could be emitted for so long unregistered.
#[test]
fn every_emitted_code_is_registered() {
    let registry = load_error_registry();
    let registered: HashSet<&str> = registry
        .error_codes
        .iter()
        .map(|entry| entry.code.as_str())
        .collect();

    let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut emitted: Vec<(String, String)> = Vec::new();
    collect_emitted_codes(&src_dir, &mut emitted);
    assert!(
        !emitted.is_empty(),
        "the scanner found no emitted codes; it is not looking at the sources"
    );

    let unregistered: Vec<String> = emitted
        .into_iter()
        .filter(|(code, _)| !registered.contains(code.as_str()))
        .map(|(code, site)| format!("{code} (emitted at {site})"))
        .collect();
    assert!(
        unregistered.is_empty(),
        "error codes emitted but missing from error_registry_v1.json:\n  {}",
        unregistered.join("\n  ")
    );
}

/// Walk `dir` and collect every `ValidationError::new("<code>", ...)` literal
/// in non-test, non-doc-comment code.
fn collect_emitted_codes(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_emitted_codes(&path, out);
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        // Cut at the first test module so test-only codes are not required to
        // be registered.
        let body = text.split("#[cfg(test)]").next().unwrap_or(&text);
        for (index, line) in body.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("///") || trimmed.starts_with("//!") || trimmed.starts_with("//")
            {
                continue;
            }
            for code in scan_new_literals(line) {
                out.push((code, format!("{}:{}", path.display(), index + 1)));
            }
        }
    }
}

/// Extract the code argument of every `ValidationError::new("...")` on `line`.
fn scan_new_literals(line: &str) -> Vec<String> {
    const NEEDLE: &str = "ValidationError::new(\"";
    let mut found = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.find(NEEDLE) {
        let after = &rest[start + NEEDLE.len()..];
        if let Some(end) = after.find('"') {
            let code = &after[..end];
            if !code.is_empty() && code.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                found.push(code.to_owned());
            }
            rest = &after[end..];
        } else {
            break;
        }
    }
    found
}
