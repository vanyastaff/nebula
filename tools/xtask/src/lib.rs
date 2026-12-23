mod changes;
mod doc_links;
mod formatting;
mod layer_map;
mod model;
mod north_star;
mod packaging;
mod pre_commit;
mod runtime_repair_red;
mod semver;
mod shard;
mod workspace;

pub use layer_map::LayerMapError;
pub use pre_commit::PlanError as PreCommitPlanError;

use std::{ffi::OsString, path::PathBuf};

use clap::{Parser, Subcommand, ValueEnum};
use thiserror::Error;

use crate::{
    changes::Comparison,
    model::Plan,
    workspace::{Workspace, find_root},
};

#[derive(Debug, Parser)]
#[command(
    name = "nebula-xtask",
    bin_name = "nebula-xtask",
    version,
    about = "Nebula repository automation"
)]
struct Cli {
    #[command(subcommand)]
    command: TopLevelCommand,
}

#[derive(Debug, Subcommand)]
enum TopLevelCommand {
    /// Validate the SDK publication closure and verify actual Cargo archives.
    Packaging {
        #[command(subcommand)]
        command: PackagingCommand,
    },
    /// Check every local Cargo package in bounded formatter invocations.
    FmtCheck,
    /// Check that relative links in tracked Markdown files resolve.
    DocLinks,
    /// Check the AGENTS.md layer map and the deny.toml layer wrappers
    /// against the workspace dependency graph.
    LayerMap,
    /// Plan owner-scoped pre-commit checks without changing CI selection.
    PreCommitPlan {
        /// Workspace-relative staged paths, passed after `--`.
        paths: Vec<PathBuf>,
    },
    /// Build a deterministic CI package plan.
    CiPlan {
        #[command(subcommand)]
        command: CiPlanCommand,
    },
    /// Validate versioned North Star post-selection gate policy.
    NorthStarGates {
        #[command(subcommand)]
        command: NorthStarGatesCommand,
    },
    /// Validate or reconcile the runtime-repair expected-failure profile.
    RuntimeRepairRed {
        #[command(subcommand)]
        command: RuntimeRepairRedCommand,
    },
}

#[derive(Debug, Subcommand)]
enum PackagingCommand {
    /// Independently verify provenance-admitted actual package archive bytes.
    VerifyArchives {
        /// Admitted NS19 publication observation JSON.
        #[arg(long)]
        report: PathBuf,
        /// Admitted directory containing exactly the selected .crate archives.
        #[arg(long)]
        archive_root: PathBuf,
    },
    /// Resolve every SDK feature through an isolated consumer and validate pins.
    Plan,
    /// Package and dry-run publish the full lockstep closure without uploading.
    Verify {
        /// New directory for actual package archives, diagnostics, and observation.
        #[arg(long)]
        output: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum CiPlanCommand {
    /// Select every Cargo workspace member.
    Full {
        #[command(flatten)]
        sharding: ShardingArgs,
    },
    /// Select changed packages and every reverse workspace dependent.
    Diff {
        /// Base Git revision. An empty or omitted value selects the full workspace.
        #[arg(long, default_value = "")]
        base: String,
        /// Head Git revision. An empty or omitted value selects the full workspace.
        #[arg(long, default_value = "")]
        head: String,
        /// Whether to compare from the merge base or directly between tips.
        #[arg(long, value_enum, default_value_t = ComparisonArg::MergeBase)]
        comparison: ComparisonArg,
        #[command(flatten)]
        sharding: ShardingArgs,
    },
    /// Select changed publishable libraries for cargo-semver-checks.
    Semver {
        /// Base Git revision whose package metadata defines the baseline.
        #[arg(long)]
        base: String,
        /// Head Git revision represented by the current checkout.
        #[arg(long)]
        head: String,
        /// Whether to compare from the merge base or directly between tips.
        #[arg(long, value_enum, default_value_t = ComparisonArg::Direct)]
        comparison: ComparisonArg,
        /// Apply branded SDK/transport compatibility policy after metadata selection.
        #[arg(long)]
        supported_surface: bool,
    },
}

#[derive(Debug, clap::Args)]
struct ShardingArgs {
    /// Group the selected packages into at most this many balanced test jobs.
    /// Omitted, the plan lists one entry per package.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=16))]
    shards: Option<u8>,
}

#[derive(Debug, Subcommand)]
enum NorthStarGatesCommand {
    /// Validate the registry, evidence schema, and required-CI bindings.
    Validate,
    /// Verify bounded runtime-authority artifacts; fails closed until semantic policy is complete.
    VerifyRuntimeAuthority {
        /// Immutable directory containing observation artifacts.
        #[arg(long)]
        artifact_root: PathBuf,
        /// Trusted runner-supplied provenance, kept outside the artifact directory.
        #[arg(long)]
        expected_provenance: PathBuf,
        /// Manifest SHA-256 authenticated outside the downloaded artifact channel.
        #[arg(long)]
        expected_provenance_sha256: String,
        /// Exact 40-character revision this verifying job is running.
        #[arg(long)]
        source_revision: String,
        /// Repository identity of this verifying job.
        #[arg(long)]
        repository: String,
        /// Numeric workflow run identity of this verifying job.
        #[arg(long)]
        run_id: String,
        /// Positive workflow attempt of this verifying job.
        #[arg(long)]
        run_attempt: u32,
    },
    /// Build and verify provenance-bound runtime-authority artifacts from raw reports.
    BuildRuntimeAuthorityBundle {
        /// Directory containing raw behavior reports from the required jobs.
        #[arg(long)]
        observation_root: PathBuf,
        /// New directory that will receive the immutable verification artifacts.
        #[arg(long)]
        artifact_root: PathBuf,
        /// New trusted provenance manifest outside the artifact directory.
        #[arg(long)]
        expected_provenance: PathBuf,
        /// Exact 40-character source revision tested by the runner.
        #[arg(long)]
        source_revision: String,
        /// Repository identity supplied by the trusted runner.
        #[arg(long)]
        repository: String,
        /// Workflow path supplied by the trusted runner.
        #[arg(long)]
        workflow_path: String,
        /// Producer job identity supplied by the trusted runner.
        #[arg(long)]
        job_id: String,
        /// Numeric workflow run identity supplied by the trusted runner.
        #[arg(long)]
        run_id: String,
        /// Positive workflow attempt supplied by the trusted runner.
        #[arg(long)]
        run_attempt: u32,
        /// Exact compiler/toolchain description used to build the producers.
        #[arg(long)]
        toolchain: String,
    },
}

#[derive(Debug, Subcommand)]
enum RuntimeRepairRedCommand {
    /// Validate the versioned expected-case manifest without running RED tests.
    ValidateManifest,
    /// Verify raw nextest status and JUnit against the exact expected failures.
    Verify {
        /// Raw cargo-nextest exit code. Only 100 (TEST_RUN_FAILED) is accepted.
        #[arg(long)]
        nextest_exit_code: u8,
        /// JUnit report emitted by the runtime-repair-red nextest profile.
        #[arg(long)]
        junit: PathBuf,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ComparisonArg {
    MergeBase,
    Direct,
}

impl From<ComparisonArg> for Comparison {
    fn from(value: ComparisonArg) -> Self {
        match value {
            ComparisonArg::MergeBase => Self::MergeBase,
            ComparisonArg::Direct => Self::Direct,
        }
    }
}

/// Executes the xtask and returns its complete stdout payload.
///
/// The payload is constructed and validated in memory so failures never emit
/// a partial CI plan.
pub fn execute<I, T>(args: I) -> Result<Vec<u8>, XtaskError>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = Cli::try_parse_from(args)?;
    let cwd = std::env::current_dir().map_err(XtaskError::CurrentDirectory)?;
    execute_in(&cwd, cli)
}

fn execute_in(cwd: &std::path::Path, cli: Cli) -> Result<Vec<u8>, XtaskError> {
    match cli.command {
        TopLevelCommand::Packaging { command } => {
            let root = find_root(cwd)?;
            match command {
                PackagingCommand::VerifyArchives {
                    report,
                    archive_root,
                } => packaging::verify_archive_report(&root, &report, &archive_root)
                    .map_err(XtaskError::Packaging),
                PackagingCommand::Plan => {
                    serde_json::to_vec(&packaging::plan(&root)?).map_err(XtaskError::Json)
                },
                PackagingCommand::Verify { output } => {
                    packaging::verify(&root, &output).map_err(XtaskError::Packaging)
                },
            }
        },
        TopLevelCommand::FmtCheck => {
            formatting::check(cwd)?;
            Ok(Vec::new())
        },
        TopLevelCommand::DocLinks => {
            doc_links::check(cwd)?;
            Ok(Vec::new())
        },
        TopLevelCommand::LayerMap => {
            layer_map::check_workspace(&find_root(cwd)?)?;
            Ok(Vec::new())
        },
        TopLevelCommand::PreCommitPlan { paths } => pre_commit::plan(cwd, &paths),
        TopLevelCommand::CiPlan { command } => {
            let workspace = Workspace::load(cwd)?;
            let (plan, sharding) = match command {
                CiPlanCommand::Full { sharding } => {
                    (Plan::full(&workspace, "full-request")?, sharding)
                },
                CiPlanCommand::Diff {
                    base,
                    head,
                    comparison,
                    sharding,
                } => {
                    let plan = if base.trim().is_empty() || head.trim().is_empty() {
                        Plan::full(&workspace, "missing-diff-sha")?
                    } else {
                        let changes = changes::git_diff(
                            workspace.root(),
                            base.trim(),
                            head.trim(),
                            comparison.into(),
                        )?;
                        Plan::from_changes(&workspace, changes)?
                    };
                    (plan, sharding)
                },
                CiPlanCommand::Semver {
                    base,
                    head,
                    comparison,
                    supported_surface,
                } => {
                    return semver::plan(
                        &workspace,
                        base.trim(),
                        head.trim(),
                        comparison.into(),
                        supported_surface,
                    );
                },
            };
            match sharding.shards {
                Some(max_shards) => plan
                    .into_sharded(&workspace, usize::from(max_shards))
                    .to_json_line(),
                None => plan.to_json_line(),
            }
        },
        TopLevelCommand::NorthStarGates {
            command: NorthStarGatesCommand::Validate,
        } => north_star::validate(&find_root(cwd)?)?
            .to_json_line()
            .map_err(XtaskError::Json),
        TopLevelCommand::NorthStarGates {
            command:
                NorthStarGatesCommand::VerifyRuntimeAuthority {
                    artifact_root,
                    expected_provenance,
                    expected_provenance_sha256,
                    source_revision,
                    repository,
                    run_id,
                    run_attempt,
                },
        } => north_star::verify_runtime_authority(
            &find_root(cwd)?,
            &artifact_root,
            &expected_provenance,
            &expected_provenance_sha256,
            &north_star::RunnerIdentity {
                source_revision,
                repository,
                run_id,
                run_attempt,
            },
        )
        .map_err(XtaskError::RuntimeAuthority),
        TopLevelCommand::NorthStarGates {
            command:
                NorthStarGatesCommand::BuildRuntimeAuthorityBundle {
                    observation_root,
                    artifact_root,
                    expected_provenance,
                    source_revision,
                    repository,
                    workflow_path,
                    job_id,
                    run_id,
                    run_attempt,
                    toolchain,
                },
        } => {
            north_star::build_runtime_authority_bundle(&north_star::RuntimeAuthorityBundleRequest {
                workspace_root: find_root(cwd)?,
                observation_root,
                artifact_root,
                expected_provenance,
                source_revision,
                repository,
                workflow_path,
                job_id,
                run_id,
                run_attempt,
                toolchain,
            })
            .map_err(XtaskError::RuntimeAuthority)
        },
        TopLevelCommand::RuntimeRepairRed { command } => {
            let workspace_root = find_root(cwd)?;
            match command {
                RuntimeRepairRedCommand::ValidateManifest => {
                    runtime_repair_red::validate_manifest(&workspace_root)?
                        .to_json_line()
                        .map_err(XtaskError::Json)
                },
                RuntimeRepairRedCommand::Verify {
                    nextest_exit_code,
                    junit,
                } => runtime_repair_red::verify(&workspace_root, nextest_exit_code, &junit)?
                    .to_json_line()
                    .map_err(XtaskError::Json),
            }
        },
    }
}

#[derive(Debug, Error)]
pub enum XtaskError {
    #[error(transparent)]
    Packaging(#[from] packaging::PackagingError),
    #[error(transparent)]
    Formatting(#[from] formatting::FormattingError),
    #[error(transparent)]
    DocLinks(#[from] doc_links::DocLinksError),
    #[error(transparent)]
    LayerMap(#[from] LayerMapError),
    #[error(transparent)]
    PreCommit(#[from] PreCommitPlanError),
    #[error("cannot determine current directory: {0}")]
    CurrentDirectory(std::io::Error),
    #[error("invalid command line: {0}")]
    CommandLine(#[from] clap::Error),
    #[error("cargo metadata failed: {0}")]
    Metadata(#[from] cargo_metadata::Error),
    #[error("cargo metadata did not contain a dependency resolve graph")]
    MissingResolve,
    #[error("workspace member `{0}` is absent from cargo metadata packages")]
    MissingWorkspacePackage(String),
    #[error("manifest `{manifest}` is outside workspace root `{root}`")]
    ManifestOutsideWorkspace { manifest: PathBuf, root: PathBuf },
    #[error("workspace has duplicate package name `{0}`")]
    DuplicatePackageName(String),
    #[error("package `{package}` has invalid metadata.nebula.ci policy: {detail}")]
    InvalidCiMetadata { package: String, detail: String },
    #[error("package `{package}` CI metadata names undeclared feature `{feature}`")]
    UnknownTestFeature { package: String, feature: String },
    #[error("failed to execute git diff: {0}")]
    GitIo(std::io::Error),
    #[error("git diff failed: {0}")]
    GitFailed(String),
    #[error("invalid git diff output: {0}")]
    InvalidGitOutput(String),
    #[error("CI plan contains {count} entries; maximum is {maximum}")]
    TooManyEntries { count: usize, maximum: usize },
    #[error("CI plan JSON is {size} bytes; conservative maximum is {maximum} bytes")]
    OutputTooLarge { size: usize, maximum: usize },
    #[error("cannot create temporary baseline directory: {0}")]
    BaselineTempDirectory(std::io::Error),
    #[error("cannot start `{command}` while materializing baseline: {source}")]
    BaselineCommandStart {
        command: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot wait for `{command}` while materializing baseline: {source}")]
    BaselineCommandWait {
        command: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("`{command}` did not provide its configured archive stream")]
    MissingArchiveStream { command: &'static str },
    #[error("`{command}` failed while materializing baseline with status {status}")]
    BaselineCommandFailed {
        command: &'static str,
        status: std::process::ExitStatus,
    },
    #[error("baseline workspace has duplicate package name `{0}`")]
    DuplicateBaselinePackageName(String),
    #[error("selected head package `{0}` is absent from baseline metadata")]
    MissingBaselinePackage(String),
    #[error("CI plan JSON serialization failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("cannot read workspace manifest `{path}`: {source}")]
    WorkspaceManifestRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("workspace manifest `{path}` is invalid TOML: {source}")]
    WorkspaceManifestParse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("cannot find a Cargo workspace root above `{0}`")]
    WorkspaceRootNotFound(PathBuf),
    #[error(transparent)]
    NorthStarGates(#[from] north_star::ValidationError),
    #[error(transparent)]
    RuntimeAuthority(#[from] north_star::RuntimeAuthorityError),
    #[error("{0}")]
    RuntimeRepairRed(String),
}

impl From<runtime_repair_red::VerificationError> for XtaskError {
    fn from(error: runtime_repair_red::VerificationError) -> Self {
        Self::RuntimeRepairRed(error.to_string())
    }
}
