//! A dispatcher bound on `Refreshable` rejects a non-`Refreshable` credential
//! at the dispatch site (`E0277`).
//!
//! `register_refreshable_ops` is the production dispatcher with this bound; the
//! probe calls it directly.

#[test]
fn compile_fail_engine_dispatch_capability() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/probes/engine_dispatch_non_refreshable.rs");
}
