//! Compile contract for the supported SDK perimeter.
//!
//! The fixture has exactly one Nebula dependency. Its positive binary exercises
//! typed action authoring (`ActionMetadata`, `simple_action!`, and associated
//! `Input`/`Output`), `WorkflowBuilder`, credential `TestResult`, and manual `Provider` authoring
//! with a consuming terminal hook over a non-Clone instance, using the
//! general-purpose `async-trait` dependency. This is a compile check, not runtime
//! teardown coverage. A second positive binary checks custom resource topology
//! authoring, a third the rate-limit declaration paced through the managed
//! call facade (with `resource_call_classify`: a call classified with the
//! `OperationError` constructors, whose attempt cannot be settled by hand,
//! `attempt_settle_private`), and a fourth a logger authored against the facade,
//! a fifth a derived
//! credentialed resource (`resource_credentialed`:
//! `CredentialSlot<BearerTokenCredential>` read through pinned slots), a
//! sixth an HTTP API resource over the `resource-http` adapter
//! (`resource_http`), whose transport keeps its raw client private
//! (`http_no_raw_client`), and a seventh authors a session provider and runs
//! a session through a `ResourceHandle` (`resource_session`), which must not
//! deref either (`resource_handle_no_deref`) and whose body cannot keep the
//! borrowed session (`session_escape`), and an eighth derives an action whose
//! `#[resource]` fields are resource handles (`action_resource_handle`); the
//! removed `Limited` closure family cannot wrap a client
//! (`removed_limited_wrap`), and the host-only raw leases are not exported
//! (`removed_resource_guard`, `removed_lease`): every positive binary reaches
//! its resource through a `ResourceHandle`.
//! Each negative binary targets one distinct authority or persistence
//! escape hatch that must stay unavailable, including paths below `__private`:
//! Rust documentation hiding is not access control. Procedural derives have a
//! separate SDK-only compile-pass
//! contract in `derive_external_contract.rs`.

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const FIXTURE_FILES: &[&str] = &[
    "Cargo.toml",
    "src/bin/positive.rs",
    "src/bin/resource_topology.rs",
    "src/bin/resource_rate_limit.rs",
    "src/bin/resource_call_classify.rs",
    "src/bin/attempt_settle_private.rs",
    "src/bin/removed_limited_wrap.rs",
    "src/bin/resource_managed_logger.rs",
    "src/bin/resource_credentialed.rs",
    "src/bin/resource_http.rs",
    "src/bin/http_no_raw_client.rs",
    "src/bin/removed_resource_guard.rs",
    "src/bin/removed_lease.rs",
    "src/bin/resource_session.rs",
    "src/bin/resource_handle_no_deref.rs",
    "src/bin/session_escape.rs",
    "src/bin/action_resource_handle.rs",
    "src/bin/removed_resource_from_key.rs",
    "src/bin/removed_checkpoint_policy_action.rs",
    "src/bin/removed_checkpoint_policy_prelude.rs",
    "src/bin/removed_checkpoint_policy_setter.rs",
    "src/bin/removed_credential_pattern.rs",
    "src/bin/removed_credential_extra_argument.rs",
    "src/bin/private_notice_since.rs",
    "src/bin/resource_manager.rs",
    "src/bin/resource_registry.rs",
    "src/bin/resource_release_queue.rs",
    "src/bin/authority_constructor.rs",
    "src/bin/owner_selector.rs",
    "src/bin/raw_writer.rs",
    "src/bin/admin_repository.rs",
    "src/bin/runtime_constructor.rs",
    "src/bin/unscoped_resolver.rs",
    "src/bin/operation_protocol.rs",
    "src/bin/turn_handoff.rs",
    "src/bin/removed_field_values.rs",
    "src/bin/removed_field_value.rs",
    "src/bin/compiled_program.rs",
    "src/bin/compiled_value.rs",
    "src/bin/engine_expression_context.rs",
    "src/bin/eval_future.rs",
    "src/bin/expression_context.rs",
    "src/bin/action_input.rs",
    "src/bin/prepared_action_input.rs",
    "src/bin/base_definition.rs",
    "src/bin/action_metadata.rs",
    "src/bin/credential_definition.rs",
    "src/bin/resource_definition.rs",
    "src/bin/definition_trait.rs",
    "src/bin/metadata_build_error.rs",
    "src/bin/value_tree.rs",
    "src/bin/valid_values.rs",
    "src/bin/resolved_value.rs",
    "src/bin/resolved_values.rs",
    "src/bin/resolved_lookup.rs",
    "src/bin/credential_record.rs",
    "src/bin/stateless_action_adapter.rs",
    "src/bin/resource_registration_spec.rs",
    "src/bin/resource_acquire_options.rs",
    "src/bin/resource_slot_identity.rs",
    "src/bin/remote_effect_factory.rs",
    "src/bin/action_builder.rs",
    "src/bin/hidden_resource_manager.rs",
    "src/bin/hidden_resource_factory.rs",
    "src/bin/hidden_resource_kind_activator.rs",
    "src/bin/hidden_resource_register_request.rs",
    "src/bin/hidden_resource_box_fut.rs",
    "src/bin/hidden_resource_definition.rs",
    "src/bin/hidden_resource_metadata_build_error.rs",
    "src/bin/hidden_resource_slot_identity.rs",
    "src/bin/hidden_resource_bridge_field.rs",
];

const FORBIDDEN: &[(&str, &str)] = &[
    ("removed_checkpoint_policy_action", "CheckpointPolicy"),
    ("removed_checkpoint_policy_prelude", "CheckpointPolicy"),
    ("resource_manager", "Manager"),
    ("resource_registry", "Registry"),
    ("resource_release_queue", "ReleaseQueue"),
    ("removed_resource_guard", "ResourceGuard"),
    ("removed_lease", "Lease"),
    ("authority_constructor", "Principal"),
    ("owner_selector", "CredentialOwner"),
    ("raw_writer", "CredentialPersistence"),
    ("admin_repository", "OwnerScopedCredentialRepository"),
    ("runtime_constructor", "CredentialService"),
    ("unscoped_resolver", "CredentialResolver"),
    ("operation_protocol", "PreparedEffectContract"),
    ("turn_handoff", "ExecutionTurnHandoff"),
    ("removed_field_values", "FieldValues"),
    ("removed_field_value", "FieldValue"),
    ("compiled_program", "CompiledProgram"),
    ("compiled_value", "CompiledValue"),
    ("engine_expression_context", "EngineExpressionContext"),
    ("eval_future", "EvalFuture"),
    ("expression_context", "ExpressionContext"),
    ("action_input", "ActionInput"),
    ("prepared_action_input", "PreparedActionInput"),
    ("base_definition", "BaseDefinition"),
    ("action_metadata", "ActionDefinition"),
    ("credential_definition", "CredentialDefinition"),
    ("resource_definition", "ResourceDefinition"),
    ("definition_trait", "Definition"),
    ("metadata_build_error", "MetadataBuildError"),
    ("value_tree", "ValueTree"),
    ("valid_values", "ValidValues"),
    ("resolved_value", "ResolvedValue"),
    ("resolved_values", "ResolvedValues"),
    ("resolved_lookup", "ResolvedLookup"),
    ("credential_record", "CredentialRecord"),
    ("stateless_action_adapter", "StatelessActionAdapter"),
    ("resource_registration_spec", "RegistrationSpec"),
    ("resource_acquire_options", "AcquireOptions"),
    ("resource_slot_identity", "SlotIdentity"),
    ("remote_effect_factory", "RemoteEffectFactory"),
    ("action_builder", "ActionBuilder"),
    ("hidden_resource_manager", "Manager"),
    ("hidden_resource_factory", "ResourceFactory"),
    ("hidden_resource_kind_activator", "factory"),
    ("hidden_resource_register_request", "factory"),
    ("hidden_resource_box_fut", "factory"),
    ("hidden_resource_definition", "ResourceDefinition"),
    (
        "hidden_resource_metadata_build_error",
        "ResourceAdmissionError",
    ),
    ("hidden_resource_slot_identity", "SlotIdentity"),
];

const OPAQUE: &[(&str, &str)] = &[
    ("hidden_resource_bridge_field", "factory"),
    ("private_notice_since", "since"),
];

const REMOVED_CATALOG_API: &[(&str, &str, &str)] = &[
    (
        "removed_checkpoint_policy_setter",
        "with_checkpoint_policy",
        "ActionMetadata",
    ),
    // rustc names the catalog metadata by the SDK path the probe imports.
    (
        "removed_resource_from_key",
        "from_key",
        "nebula_sdk::prelude::Metadata",
    ),
    (
        "removed_credential_pattern",
        "pattern",
        "nebula_sdk::prelude::Metadata",
    ),
    ("removed_limited_wrap", "wrap", "ResourceLimiter"),
];

#[test]
fn sdk_only_consumer_cannot_name_authority_or_raw_persistence() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixture_dir = manifest_dir.join("tests/fixtures/public_perimeter_consumer");
    let fixture_manifest = fs::read_to_string(fixture_dir.join("Cargo.toml"))
        .expect("read committed public-perimeter manifest");

    let nebula_dependencies = fixture_manifest
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("nebula-") && line.contains('='))
        .collect::<Vec<_>>();
    assert_eq!(
        nebula_dependencies,
        [format!(
            "nebula-sdk = {{ version = \"={}\", default-features = false, features = [\"http\", \"resource-http\"] }}",
            env!("CARGO_PKG_VERSION")
        )
        .as_str()],
        "fixture must have exactly one Nebula dependency: nebula-sdk"
    );

    let temp = tempfile::tempdir().expect("create isolated public-perimeter directory");
    copy_fixture(&fixture_dir, temp.path());

    let sdk_path = manifest_dir
        .canonicalize()
        .expect("canonicalize local nebula-sdk path");
    let mut patched_manifest = fixture_manifest;
    patched_manifest.push_str(&format!(
        "\n[patch.crates-io]\nnebula-sdk = {{ path = \"{}\" }}\n",
        toml_basic_string(&sdk_path)
    ));
    fs::write(temp.path().join("Cargo.toml"), patched_manifest)
        .expect("write patched public-perimeter manifest");

    let workspace_root = manifest_dir.join("../..");
    fs::copy(
        workspace_root.join("Cargo.lock"),
        temp.path().join("Cargo.lock"),
    )
    .expect("copy workspace lockfile into public-perimeter fixture");

    for &(binary, forbidden_segment) in FORBIDDEN {
        let output = cargo_probe(temp.path(), "check", binary);
        assert!(
            !output.status.success(),
            "forbidden perimeter probe `{binary}` unexpectedly compiled"
        );
        let diagnostics = compiler_errors(&output);
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.message.contains(forbidden_segment)
                    && diagnostic.highlighted == forbidden_segment
                    && (diagnostic.message.contains("could not find")
                        || diagnostic.message.contains("cannot find")
                        || diagnostic.message.contains("unresolved import"))
            }),
            "probe `{binary}` did not produce an exact missing-leaf diagnostic for \
             `{forbidden_segment}`; diagnostics: {diagnostics:#?}\n{}",
            render_output(&output)
        );

        let rendered = render_output(&output);
        let lower = rendered.to_ascii_lowercase();
        for unrelated in [
            "no matching package named",
            "failed to get `nebula-sdk`",
            "failed to load source for dependency",
            "could not find `integration` in `nebula_sdk`",
            "could not find `credential` in `integration`",
        ] {
            assert!(
                !lower.contains(unrelated),
                "probe `{binary}` failed for unrelated reason `{unrelated}`:\n{}",
                render_output(&output)
            );
        }
    }

    for &(binary, private_segment) in OPAQUE {
        let output = cargo_probe(temp.path(), "check", binary);
        assert!(
            !output.status.success(),
            "opaque bridge probe `{binary}` unexpectedly compiled"
        );
        let diagnostics = compiler_errors(&output);
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.message.contains(private_segment)
                    && diagnostic.highlighted == private_segment
                    && diagnostic.message.contains("private")
            }),
            "probe `{binary}` did not produce an exact private-member diagnostic for \
             `{private_segment}`; diagnostics: {diagnostics:#?}\n{}",
            render_output(&output)
        );
    }

    for &(binary, removed_symbol, draft_type) in REMOVED_CATALOG_API {
        let output = cargo_probe(temp.path(), "check", binary);
        assert!(
            !output.status.success(),
            "removed catalog API `{binary}` unexpectedly compiled"
        );
        let diagnostics = compiler_errors(&output);
        std::assert_matches!(
            diagnostics.as_slice(),
            [error] if error.code.as_deref() == Some("E0599")
                && error.highlighted == removed_symbol
                && error.message.contains(&format!("`{removed_symbol}`"))
                && error.message.contains(&format!("`{draft_type}`")),
            "probe `{binary}` must fail only for the removed `{draft_type}::{removed_symbol}`: {}",
            render_output(&output)
        );
    }

    let arity = cargo_probe(temp.path(), "check", "removed_credential_extra_argument");
    assert!(
        !arity.status.success(),
        "removed credential key or pattern argument unexpectedly compiled"
    );
    let diagnostics = compiler_errors(&arity);
    std::assert_matches!(
        diagnostics.as_slice(),
        [error] if error.code.as_deref() == Some("E0061")
            && error.message.split_whitespace()
                .filter_map(|word| word.parse::<usize>().ok())
                .eq([2, 3]),
        "credential constructor must reject three arguments when it takes two: {}",
        render_output(&arity)
    );

    let row_no_deref = cargo_probe(temp.path(), "check", "resource_handle_no_deref");
    assert!(
        !row_no_deref.status.success(),
        "a resource handle unexpectedly dereferenced to an instance"
    );
    let diagnostics = compiler_errors(&row_no_deref);
    std::assert_matches!(
        diagnostics.as_slice(),
        [error] if error.code.as_deref() == Some("E0614")
            && error.message.contains("ResourceHandle"),
        "the resource handle must fail only for its missing `Deref`: {}",
        render_output(&row_no_deref)
    );

    let escape = cargo_probe(temp.path(), "check", "session_escape");
    assert!(
        !escape.status.success(),
        "a session body unexpectedly kept its borrowed session"
    );
    let diagnostics = compiler_errors(&escape);
    assert!(
        diagnostics
            .iter()
            .any(|error| error.code.as_deref() == Some("E0521")
                && error.highlighted == "escaped = Some(tx)"),
        "the escape must fail as borrowed data escaping the session body: {}",
        render_output(&escape)
    );

    let hand_settled = cargo_probe(temp.path(), "check", "attempt_settle_private");
    assert!(
        !hand_settled.status.success(),
        "an author unexpectedly settled an attempt by hand"
    );
    let diagnostics = compiler_errors(&hand_settled);
    std::assert_matches!(
        diagnostics.as_slice(),
        [error] if error.code.as_deref() == Some("E0624")
            && error.highlighted == "settle",
        "`Attempt::settle` must fail only as private: {}",
        render_output(&hand_settled)
    );

    let raw_client = cargo_probe(temp.path(), "check", "http_no_raw_client");
    assert!(
        !raw_client.status.success(),
        "the HTTP transport unexpectedly exposed its raw client"
    );
    let diagnostics = compiler_errors(&raw_client);
    std::assert_matches!(
        diagnostics.as_slice(),
        [error] if error.code.as_deref() == Some("E0616")
            && error.highlighted == "inner"
            && error.message.contains("HttpTransport"),
        "the HTTP transport must fail only for its private client: {}",
        render_output(&raw_client)
    );

    // One strict clippy pass over every positive probe: separate passes
    // re-resolve the whole dependency graph each time for no extra coverage.
    let positives = [
        "positive",
        "resource_topology",
        "resource_rate_limit",
        "resource_call_classify",
        "resource_managed_logger",
        "resource_session",
        "resource_credentialed",
        "resource_http",
        "action_resource_handle",
    ];
    let output = cargo_positive_bins(temp.path(), "clippy", &positives);
    assert!(
        output.status.success(),
        "positive SDK probes {positives:?} must pass strict clippy:\n{}",
        render_output(&output)
    );

    // Compile the same fresh runtime binaries together so Cargo can schedule
    // their code generation concurrently before each existing execution proof.
    let compiled = cargo_positive_bins(temp.path(), "build", &positives);
    assert!(
        compiled.status.success(),
        "SDK perimeter runtime binaries must compile:\n{}",
        render_output(&compiled)
    );

    let positive = cargo_probe(temp.path(), "run", "positive");
    assert!(
        positive.status.success(),
        "supported SDK authoring path must compile and its assertions must pass:\n{}",
        render_output(&positive)
    );
    let topology = cargo_probe(temp.path(), "run", "resource_topology");
    assert!(
        topology.status.success(),
        "custom topology authoring witness must compile and execute:\n{}",
        render_output(&topology)
    );
    let rate_limit = cargo_probe(temp.path(), "run", "resource_rate_limit");
    assert!(
        rate_limit.status.success(),
        "rate-limit authoring through the SDK alone must compile and execute:\n{}",
        render_output(&rate_limit)
    );
    let classified = cargo_probe(temp.path(), "run", "resource_call_classify");
    assert!(
        classified.status.success(),
        "a classified call through the SDK alone must compile and execute:\n{}",
        render_output(&classified)
    );
    let managed = cargo_probe(temp.path(), "run", "resource_managed_logger");
    assert!(
        managed.status.success(),
        "managed call facade authoring through the SDK alone must compile and execute:\n{}",
        render_output(&managed)
    );
    let session = cargo_probe(temp.path(), "run", "resource_session");
    assert!(
        session.status.success(),
        "session provider authoring through the SDK alone must compile and execute:\n{}",
        render_output(&session)
    );
    let credentialed = cargo_probe(temp.path(), "run", "resource_credentialed");
    assert!(
        credentialed.status.success(),
        "a derived credentialed resource through the SDK alone must compile and execute:\n{}",
        render_output(&credentialed)
    );
    let http = cargo_probe(temp.path(), "run", "resource_http");
    assert!(
        http.status.success(),
        "an HTTP API resource through the SDK alone must compile and execute:\n{}",
        render_output(&http)
    );
    let action_row = cargo_probe(temp.path(), "run", "action_resource_handle");
    assert!(
        action_row.status.success(),
        "an action with resource handle fields through the SDK alone must compile and execute:\n{}",
        render_output(&action_row)
    );
}

#[test]
fn macro_private_surface_matches_the_explicit_allowlist() {
    const EXPECTED: &str = r#"
        pub mod __private {
            pub mod action {
                pub use nebula_action::{
                    Action, ActionContext, ActionContextExt, ActionEffectContract, ActionError,
                    ActionMetadata, ActionResult, FromWorkflowNode, MetadataVersion,
                    StatelessAction, metadata_name,
                };
            }
            pub mod core {
                pub use nebula_core::{
                    ActionKey, CredentialKey, DeclaresDependencies, Dependencies, ResourceKey,
                    SlotField, SlotKind,
                };
                pub mod auth {
                    pub use nebula_core::auth::{
                        AuthPattern, AuthScheme, ExternalScheme, PublicScheme, SensitiveScheme,
                    };
                }
                pub mod sync {
                    pub use nebula_core::sync::Lazy;
                }
            }
            pub mod credential {
                pub use nebula_credential::{
                    AuthScheme, Component, Credential, CredentialGuard, CredentialGuardMetadata,
                    CredentialLifecycle, CredentialPolicy, CredentialState, Dynamic,
                    ErasedCredentialGuard, Interactive, Metadata, RefreshPolicy, RefreshStrategy,
                    Refreshable, Revocable, RevokeStrategy, Testable,
                    key_of, kind, metadata_name, schema_of,
                };
                pub mod contract {
                    pub mod plugin_capability_report {
                        pub use nebula_credential::contract::plugin_capability_report::{
                            IsDynamic, IsInteractive, IsRefreshable, IsRevocable, IsTestable,
                        };
                    }
                }
            }
            pub mod plugin {
                pub use nebula_plugin::{Plugin, PluginKey, PluginManifest};
            }
            pub mod resource {
                pub use nebula_resource::{
                    __assert_provider_key, ConfigFingerprint, Error, HasCredentialSlots, PinSlots,
                    ResourceConfig, SlotInstallError, SlotUpdate, key_of,
                };
                pub mod contribution {
                    pub use crate::resource_contribution::{
                        ResourceContribution, ResourceContributionBridge,
                    };
                }
                #[expect(
                    clippy::module_inception,
                    reason = "the hidden macro ABI mirrors nebula_resource::resource paths emitted by existing derives"
                )]
                pub mod resource {
                    pub use nebula_resource::resource::Provider;
                }
                pub mod topology {
                    pub use nebula_resource::topology::{Pooled, Resident, Topology};
                    pub mod pooled {
                        pub mod config {
                            pub use nebula_resource::topology::pooled::config::Config;
                        }
                    }
                    pub mod resident {
                        pub mod config {
                            pub use nebula_resource::topology::resident::config::Config;
                        }
                    }
                }
            }
            pub mod schema {
                pub use nebula_schema::PropertyTypeContract as PropertyType;
                pub use nebula_schema::{
                    AdmittedSchemaGraph, AuthoredValue, BooleanWidget, ExpressionMode, FieldKey, FieldPath,
                    HasSchema, HasSelectOptions, InputCodec, InputHint, ListWidget, LoaderRegistry,
                    NumberWidget, ObjectWidget, OutputCodec, Property, RootShape, Rule, ScalarKind, ScalarSchema, Schema,
                    SchemaDirection, SchemaTypeBuilder, SchemaTypeUse, SecretInput, SecretWidget,
                    SelectOption, SelectWidget, SerdeTagging, StringWidget, TextFormat, ValidSchema,
                    ValidationError, ValidationReport, VisibilityMode,
                };
                pub mod error {
                    pub use nebula_schema::error::ValidationReport;
                }
                pub mod __private {
                    pub use nebula_schema::__private::{
                        LiteralFieldKey, embedded_record_fields, embedded_text, embedded_union,
                        field_key_from_validated_literal,
                        list_item_fields, list_item_union, serde, serde_json, tracing, union_newtype_payload,
                        union_payload_fields, validator,
                    };
                }
            }
            pub mod validator {
                pub use nebula_validator::validators;
                pub mod combinators {
                    pub use nebula_validator::combinators::{SelfValidating, and, nested_validator, or};
                }
                pub mod foundation {
                    pub use nebula_validator::foundation::{Validate, ValidationError, ValidationErrors};
                }
                pub mod __private {
                    pub mod regex {
                        pub use nebula_validator::__private::regex::Regex;
                    }
                }
            }
            pub mod workflow {
                pub use nebula_workflow::NodeDefinition;
            }
            pub use semver;
        }
    "#;

    let source = include_str!("../src/lib.rs");
    let start = source
        .find("pub mod __private {")
        .expect("SDK macro-private module exists");
    let tail = &source[start..];
    let end = tail
        .find("\npub mod action;")
        .expect("macro-private module precedes public persona modules");
    assert_eq!(
        normalize_private_surface(&tail[..end]),
        normalize_private_surface(EXPECTED),
        "any macro-private export requires an explicit perimeter review"
    );
}

#[derive(Debug)]
struct CompilerError {
    code: Option<String>,
    message: String,
    highlighted: String,
}

fn compiler_errors(output: &Output) -> Vec<CompilerError> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|value| {
            value.get("reason").and_then(serde_json::Value::as_str) == Some("compiler-message")
        })
        .filter_map(|value| {
            let diagnostic = value.get("message")?;
            if diagnostic.get("level")?.as_str()? != "error" {
                return None;
            }
            let code = diagnostic
                .get("code")
                .and_then(|code| code.get("code"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let message = diagnostic.get("message")?.as_str()?.to_owned();
            let span = diagnostic.get("spans")?.as_array()?.iter().find(|span| {
                span.get("is_primary").and_then(serde_json::Value::as_bool) == Some(true)
            })?;
            let text = span.get("text")?.as_array()?.first()?;
            let source = text.get("text")?.as_str()?;
            let start = text.get("highlight_start")?.as_u64()?.checked_sub(1)? as usize;
            let end = text.get("highlight_end")?.as_u64()?.checked_sub(1)? as usize;
            let highlighted = source
                .chars()
                .skip(start)
                .take(end.saturating_sub(start))
                .collect();
            Some(CompilerError {
                code,
                message,
                highlighted,
            })
        })
        .collect()
}

fn normalize_private_surface(source: &str) -> String {
    source
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty() && !line.starts_with("///") && !line.starts_with("#[doc(hidden)]")
        })
        .flat_map(str::split_whitespace)
        .collect::<String>()
}

fn copy_fixture(source_root: &Path, destination_root: &Path) {
    for relative in FIXTURE_FILES {
        let source = source_root.join(relative);
        let destination = destination_root.join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).expect("create temporary fixture directory");
        }
        fs::copy(source, destination).expect("copy committed fixture into temporary directory");
    }
}

fn fixture_target_dir() -> PathBuf {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let target_root = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.join("target"));
    let target_root = if target_root.is_absolute() {
        target_root
    } else {
        workspace_root.join(target_root)
    };
    // Keep every temporary consumer fresh while retaining Cargo's dependency
    // fingerprints in a fixture cache separate from the parent build lock.
    target_root
        .join("sdk-external-contract")
        .join("public_perimeter_consumer")
}

fn cargo_probe(fixture_root: &Path, command: &str, binary: &str) -> Output {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let mut invocation = Command::new(cargo);
    invocation.current_dir(fixture_root).args([
        command,
        "--offline",
        "--quiet",
        "--message-format=json",
        "--bin",
        binary,
    ]);
    if command == "clippy" {
        invocation.args(["--", "-D", "warnings"]);
    }
    invocation
        .env("CARGO_TERM_COLOR", "never")
        .env("CARGO_TARGET_DIR", fixture_target_dir())
        .output()
        .expect("run cargo probe for external SDK perimeter consumer")
}

/// Compile or lint the positive fixture binaries in one Cargo invocation.
fn cargo_positive_bins(fixture_root: &Path, command: &str, binaries: &[&str]) -> Output {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let mut invocation = Command::new(cargo);
    invocation.current_dir(fixture_root).args([
        command,
        "--offline",
        "--quiet",
        "--message-format=json",
    ]);
    for binary in binaries {
        invocation.args(["--bin", binary]);
    }
    if command == "clippy" {
        invocation.args(["--", "-D", "warnings"]);
    }
    invocation
        .env("CARGO_TERM_COLOR", "never")
        .env("CARGO_TARGET_DIR", fixture_target_dir())
        .output()
        .expect("compile or lint external SDK perimeter consumer binaries")
}

fn toml_basic_string(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn render_output(output: &Output) -> String {
    format!(
        "status: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}
