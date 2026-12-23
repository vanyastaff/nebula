use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use cargo_metadata::PackageId;
use serde::Serialize;

use crate::{
    XtaskError,
    changes::{ChangeKind, Changes, PathRole},
    shard,
    workspace::{Owner, Workspace},
};

const SCHEMA_VERSION: u8 = 1;
const MAX_ENTRIES: usize = 256;
// GitHub accounts job outputs approximately as UTF-16. Keeping the complete
// UTF-8 plan below 450 KiB leaves headroom below its 1 MiB per-job limit after
// the matrix wrapper, output keys, and worst-case two-byte accounting.
const MAX_OUTPUT_BYTES: usize = 450 * 1024;

#[derive(Debug, Serialize)]
pub(crate) struct Plan {
    schema_version: u8,
    scope: Scope,
    reason: String,
    count: usize,
    pub(crate) include: Vec<PlanEntry>,
}

#[derive(Debug)]
pub(crate) struct Selection {
    pub(crate) scope: Scope,
    pub(crate) reason: String,
    pub(crate) package_ids: BTreeSet<PackageId>,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Scope {
    Full,
    Diff,
}

#[derive(Debug, Serialize)]
pub(crate) struct PlanEntry {
    pub(crate) package: String,
    pub(crate) test_features: Vec<String>,
}

/// The same selection as [`Plan`], grouped into the jobs that will test it.
///
/// `shard` keeps its number from the whole-workspace assignment, so a diff plan
/// can skip numbers but never moves a package to another shard. Each CI shard
/// therefore restores the dependency cache the main branch built for exactly
/// the packages it is about to test.
#[derive(Debug, Serialize)]
pub(crate) struct ShardedPlan {
    schema_version: u8,
    scope: Scope,
    reason: String,
    count: usize,
    shard_count: usize,
    include: Vec<PlanShard>,
}

#[derive(Debug, Serialize)]
struct PlanShard {
    shard: usize,
    packages: Vec<PlanEntry>,
}

impl ShardedPlan {
    pub(crate) fn to_json_line(&self) -> Result<Vec<u8>, XtaskError> {
        bounded_json_line(self)
    }
}

fn bounded_json_line(plan: &impl Serialize) -> Result<Vec<u8>, XtaskError> {
    let mut output = serde_json::to_vec(plan)?;
    output.push(b'\n');
    if output.len() > MAX_OUTPUT_BYTES {
        return Err(XtaskError::OutputTooLarge {
            size: output.len(),
            maximum: MAX_OUTPUT_BYTES,
        });
    }
    Ok(output)
}

impl Plan {
    pub(crate) fn full(workspace: &Workspace, reason: &str) -> Result<Self, XtaskError> {
        Self::from_selection(workspace, Selection::full(workspace, reason))
    }

    pub(crate) fn from_changes(
        workspace: &Workspace,
        changes: Changes,
    ) -> Result<Self, XtaskError> {
        Self::from_selection(workspace, Selection::from_changes(workspace, changes))
    }

    fn from_selection(workspace: &Workspace, selection: Selection) -> Result<Self, XtaskError> {
        Self::new(
            selection.scope,
            selection.reason,
            workspace.entries(selection.package_ids)?,
        )
    }

    pub(crate) fn to_json_line(&self) -> Result<Vec<u8>, XtaskError> {
        bounded_json_line(self)
    }

    /// Groups the selected packages into at most `max_shards` test jobs.
    pub(crate) fn into_sharded(self, workspace: &Workspace, max_shards: usize) -> ShardedPlan {
        let assignment = shard::assign(&workspace.test_weights(), max_shards);
        let mut packages_by_shard = BTreeMap::<usize, Vec<PlanEntry>>::new();
        for entry in self.include {
            // Falling back to the first shard means a selected package is tested
            // even if the assignment ever misses it.
            let shard = assignment
                .get(entry.package.as_str())
                .copied()
                .unwrap_or_default();
            packages_by_shard.entry(shard).or_default().push(entry);
        }
        ShardedPlan {
            schema_version: SCHEMA_VERSION,
            scope: self.scope,
            reason: self.reason,
            count: self.count,
            shard_count: packages_by_shard.len(),
            include: packages_by_shard
                .into_iter()
                .map(|(shard, packages)| PlanShard { shard, packages })
                .collect(),
        }
    }

    fn new(
        scope: Scope,
        reason: impl Into<String>,
        mut include: Vec<PlanEntry>,
    ) -> Result<Self, XtaskError> {
        include.sort_by(|left, right| left.package.cmp(&right.package));
        include.dedup_by(|left, right| left.package == right.package);
        if include.len() > MAX_ENTRIES {
            return Err(XtaskError::TooManyEntries {
                count: include.len(),
                maximum: MAX_ENTRIES,
            });
        }
        Ok(Self {
            schema_version: SCHEMA_VERSION,
            scope,
            reason: reason.into(),
            count: include.len(),
            include,
        })
    }
}

impl Selection {
    pub(crate) fn full(workspace: &Workspace, reason: impl Into<String>) -> Self {
        Self {
            scope: Scope::Full,
            reason: reason.into(),
            package_ids: workspace.all_package_ids(),
        }
    }

    pub(crate) fn from_changes(workspace: &Workspace, changes: Changes) -> Self {
        if let Some(reason) = changes.conservative_reason {
            return Self::full(workspace, format!("conservative-diff:{reason}"));
        }
        if let Some(path) = first_path_of_kind(&changes, ChangeKind::Deleted) {
            return Self::full(workspace, format!("deleted-path:{path}"));
        }
        if let Some(path) = changes
            .paths
            .iter()
            .map(|change| change.path.as_str())
            .find(|path| is_bootstrap_path(path))
        {
            return Self::full(workspace, format!("bootstrap-change:{path}"));
        }
        if let Some(path) = changes
            .paths
            .iter()
            .map(|change| change.path.as_str())
            .find(|path| is_excluded_fuzz_path(path))
        {
            return Self::full(workspace, format!("excluded-fuzz-change:{path}"));
        }

        let mut owners = BTreeSet::<PackageId>::new();
        let mut saw_docs_or_assets = false;
        for change in &changes.paths {
            match workspace.owner(Path::new(&change.path)) {
                Owner::Package(id) => {
                    owners.insert(id.clone());
                },
                Owner::Ambiguous => {
                    return Self::full(
                        workspace,
                        format!("ambiguous-package-owner:{}", change.path),
                    );
                },
                Owner::None if is_docs_or_assets_path(&change.path) => {
                    saw_docs_or_assets = true;
                },
                Owner::None => {
                    let prefix = if change.role == PathRole::Old {
                        "unresolved-old-owner"
                    } else {
                        "unowned-path"
                    };
                    return Self::full(workspace, format!("{prefix}:{}", change.path));
                },
            }
        }

        if owners.is_empty() {
            let reason = if changes.paths.is_empty() {
                "no-changes"
            } else if saw_docs_or_assets {
                "docs-assets-only"
            } else {
                "no-package-changes"
            };
            return Self {
                scope: Scope::Diff,
                reason: reason.to_owned(),
                package_ids: BTreeSet::new(),
            };
        }
        Self {
            scope: Scope::Diff,
            reason: "workspace-packages-changed".to_owned(),
            package_ids: workspace.selected_package_ids(owners),
        }
    }
}

fn first_path_of_kind(changes: &Changes, kind: ChangeKind) -> Option<&str> {
    changes
        .paths
        .iter()
        .find(|change| change.kind == kind)
        .map(|change| change.path.as_str())
}

fn is_bootstrap_path(path: &str) -> bool {
    matches!(
        path,
        "Cargo.toml"
            | "Cargo.lock"
            | "Taskfile.yml"
            | "deny.toml"
            | ".github/workflows/test-matrix.yml"
            | "scripts/pre-push-crate-diff.sh"
    ) || path.starts_with(".cargo/")
        || path.starts_with("tools/xtask/")
        || path == "rust-toolchain"
        || path.starts_with("rust-toolchain.")
}

fn is_excluded_fuzz_path(path: &str) -> bool {
    let mut components = path.split('/');
    matches!(components.next(), Some("crates"))
        && components.next().is_some()
        && matches!(components.next(), Some("fuzz"))
}

fn is_docs_or_assets_path(path: &str) -> bool {
    let has_documentation_extension = Path::new(path)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|extension| {
            ["md", "png", "jpg", "jpeg", "svg"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        });
    has_documentation_extension
        || path.starts_with("docs/")
        || path.starts_with("assets/")
        || path.starts_with(".vscode/")
        || path.starts_with(".idea/")
        || path.starts_with(".github/ISSUE_TEMPLATE/")
        || (path.starts_with("LICENSE") && !path.contains('/'))
        || matches!(
            path,
            "LICENSE"
                | "LICENSE-APACHE"
                | "LICENSE-MIT"
                | ".gitignore"
                | ".gitattributes"
                | ".editorconfig"
                | "CODEOWNERS"
                | ".github/PULL_REQUEST_TEMPLATE.md"
                | ".github/labeler.yml"
                | ".github/dependabot.yml"
        )
}

#[cfg(test)]
mod tests {
    use crate::XtaskError;

    use super::{
        MAX_OUTPUT_BYTES, Plan, PlanEntry, Scope, is_bootstrap_path, is_docs_or_assets_path,
        is_excluded_fuzz_path,
    };

    #[test]
    fn bootstrap_paths_are_explicit_and_tooling_is_always_full() {
        assert!(is_bootstrap_path("Cargo.toml"));
        assert!(is_bootstrap_path(".cargo/config.toml"));
        assert!(is_bootstrap_path("tools/xtask/README.md"));
        assert!(!is_bootstrap_path(".github/workflows/docs.yml"));
    }

    #[test]
    fn fuzz_and_docs_paths_are_classified_without_package_inference() {
        assert!(is_excluded_fuzz_path(
            "crates/parser/fuzz/fuzz_targets/value.rs"
        ));
        assert!(!is_excluded_fuzz_path("crates/parser/src/fuzz.rs"));
        assert!(is_docs_or_assets_path("crates/parser/README.md"));
        assert!(is_docs_or_assets_path("assets/architecture.svg"));
        assert!(is_docs_or_assets_path("LICENSE-BSD"));
        assert!(!is_docs_or_assets_path("scripts/release.sh"));
        assert!(!is_docs_or_assets_path(".claude/hooks/edit-guard.sh"));
    }

    #[test]
    fn serialized_output_has_conservative_github_size_limit() {
        let plan = Plan::new(
            Scope::Full,
            "size-test",
            vec![PlanEntry {
                package: "fixture".to_owned(),
                test_features: vec!["x".repeat(MAX_OUTPUT_BYTES)],
            }],
        )
        .expect("entry count is valid");

        assert!(matches!(
            plan.to_json_line(),
            Err(XtaskError::OutputTooLarge { .. })
        ));
    }
}
