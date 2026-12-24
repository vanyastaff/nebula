//! Source-level guard for the single ordered-migration schema authority.

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

fn files_below(root: &Path) -> Vec<PathBuf> {
    let mut pending = vec![root.to_owned()];
    let mut files = Vec::new();
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).expect("source directory must be readable") {
            let entry = entry.expect("source entry must be readable");
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

#[test]
fn ordered_migrations_are_the_only_embedded_schema_source() {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source_root = crate_root.join("src");
    let source_files = files_below(&source_root);

    let schema_snapshots = source_files
        .iter()
        .filter(|path| path.extension() == Some(OsStr::new("sql")))
        .collect::<Vec<_>>();
    assert!(
        schema_snapshots.is_empty(),
        "src must not contain independent SQL schema snapshots: {schema_snapshots:?}"
    );

    let rust_source = source_files
        .iter()
        .filter(|path| path.extension() == Some(OsStr::new("rs")))
        .map(|path| fs::read_to_string(path).expect("Rust source must be UTF-8"))
        .collect::<String>();
    assert!(
        !rust_source.contains("SCHEMA_SQL"),
        "the removed snapshot constant must not be recreated"
    );
    assert!(
        !rust_source.contains("include_str!(\"schema.sql\")"),
        "setup must not embed a schema snapshot"
    );
    // SQL adapters name their migration-owned tables in Rust queries. What
    // must stay true is that ordered migrations remain their only schema
    // authority: adapter DDL would create a second divergent definition that
    // is reachable without the catalog running.
    let catalog_adapters = [
        source_root.join("sqlite/plan_flavor_catalog.rs"),
        source_root.join("postgres/plan_flavor_catalog.rs"),
        source_root.join("revision_catalog.rs"),
        source_root.join("sqlite/resource_runtime.rs"),
        source_root.join("postgres/resource_runtime.rs"),
    ];
    for adapter in &catalog_adapters {
        let source = fs::read_to_string(adapter).expect("catalog adapter source must be UTF-8");
        for forbidden_ddl in ["CREATE TABLE", "CREATE INDEX", "ALTER TABLE", "DROP TABLE"] {
            assert!(
                !source.contains(forbidden_ddl),
                "ordered migrations are the only schema authority; found `{forbidden_ddl}` in \
                 {adapter:?}"
            );
        }
    }

    // Execution-owned revision references may be written only by the
    // execution-owner start-materialization transaction. The materialized
    // keyed-start adapters insert the live reference row in the same commit as
    // the execution aggregate and its Start command; any other production API
    // that writes the reference table would still violate that ownership.
    let mut reference_insert_sites = source_files
        .iter()
        .filter(|path| path.extension() == Some(OsStr::new("rs")))
        .filter(|path| {
            fs::read_to_string(path)
                .expect("Rust source must be UTF-8")
                .contains("INSERT INTO execution_revision_references")
        })
        .collect::<Vec<_>>();
    reference_insert_sites.sort();
    let expected_insert_sites_array = [
        source_root.join("sqlite/start_acceptance.rs"),
        source_root.join("postgres/start_acceptance.rs"),
    ];
    let mut expected_insert_sites = expected_insert_sites_array.iter().collect::<Vec<_>>();
    expected_insert_sites.sort();
    assert_eq!(
        reference_insert_sites, expected_insert_sites,
        "only the execution-owner start-materialization adapters may insert \
         `execution_revision_references`"
    );

    // Terminal dereference and rollback retention are storage-owned reference
    // mutations: the SQL execution adapters update the reference row in the
    // same commit as the terminal aggregate state change, or as the contract of
    // an execution that goes on under another build, and the SQL catalog
    // adapters release expired rollback windows during bounded cleanup.
    let mut reference_update_sites = source_files
        .iter()
        .filter(|path| path.extension() == Some(OsStr::new("rs")))
        .filter(|path| {
            fs::read_to_string(path)
                .expect("Rust source must be UTF-8")
                .contains("UPDATE execution_revision_references")
        })
        .collect::<Vec<_>>();
    reference_update_sites.sort();
    let expected_update_sites_array = [
        source_root.join("postgres/execution.rs"),
        source_root.join("postgres/plan_flavor_catalog.rs"),
        source_root.join("sqlite/execution.rs"),
        source_root.join("sqlite/plan_flavor_catalog.rs"),
    ];
    let mut expected_update_sites = expected_update_sites_array.iter().collect::<Vec<_>>();
    expected_update_sites.sort();
    assert_eq!(
        reference_update_sites, expected_update_sites,
        "only the execution-owner terminal and rollback-cleanup adapters may update `execution_revision_references`"
    );

    for reference_mutation in [
        "DELETE FROM execution_revision_references",
        "activate_execution_revision",
        "persist_execution_revision_ref",
    ] {
        assert!(
            !rust_source.contains(reference_mutation),
            "revision-reference mutation belongs to the execution-owner transaction; found \
             `{reference_mutation}` in production Rust source"
        );
    }

    let migration_module_root = source_root.join("migration");
    let migration_owner = fs::read_to_string(migration_module_root.join("mod.rs"))
        .expect("migration owner must exist");
    assert!(migration_owner.contains("sqlx::migrate!(\"./migrations/sqlite\")"));
    assert!(migration_owner.contains("sqlx::migrate!(\"./migrations/postgres\")"));
    let migration_sources = files_below(&migration_module_root)
        .into_iter()
        .map(|path| fs::read_to_string(path).expect("migration source must be UTF-8"))
        .collect::<String>();
    for forbidden_dependency in ["crate::credential", "CredentialStoreStartupError"] {
        assert!(
            !migration_sources.contains(forbidden_dependency),
            "migration coordination must not depend on an aggregate: `{forbidden_dependency}`"
        );
    }

    // The migration ledger has one production observer: `migration::catalog`.
    for source_path in files_below(&source_root) {
        let is_test = source_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.ends_with("tests"));
        if source_path.starts_with(&migration_module_root) || is_test {
            continue;
        }
        let source = fs::read_to_string(&source_path).expect("source must be UTF-8");
        assert!(
            !source.contains("_sqlx_migrations"),
            "physical migration-ledger observation has one owner; found a second observer in \
             {source_path:?}"
        );
    }

    let build_script =
        fs::read_to_string(crate_root.join("build.rs")).expect("storage build script must exist");
    assert!(
        build_script.contains("cargo::rerun-if-changed=migrations"),
        "the embedded catalog must rebuild when migration files change"
    );
}
