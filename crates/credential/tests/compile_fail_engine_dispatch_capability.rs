//! A credential type that does not implement `Refreshable` cannot declare a
//! refresh (`E0277`).
//!
//! The registry runs what a type declares, so the bound has to hold where the
//! operation is declared. `#[credential]` writes the declaration; the probe
//! writes a wrong one by hand.

#[test]
fn compile_fail_engine_dispatch_capability() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/probes/engine_dispatch_non_refreshable.rs");
}
