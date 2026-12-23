//! Scopes that a type adds to the ones of the user.

/// The scopes the user chose, followed by the ones of `added` they did not.
pub(crate) fn with_scopes(chosen: &[String], added: &[&str]) -> Vec<String> {
    let missing = added
        .iter()
        .filter(|added| !chosen.iter().any(|scope| scope == *added))
        .map(|added| (*added).to_owned());
    chosen.iter().cloned().chain(missing).collect()
}
