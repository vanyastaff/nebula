# Nebula xtask

`nebula-xtask` contains repository automation whose answer must stay aligned
with Cargo's workspace graph. It is a `publish = false` workspace package and
is deliberately outside Nebula's product dependency layers.

## Full formatting check

`cargo xtask fmt-check` runs the full formatting gate used by `task fmt:check`
and `task quality`. It reads locked Cargo metadata with all features and checks
every local package, including local path dependencies outside the workspace.
Registry and Git sources are excluded, as with `cargo fmt --all`. Each package
gets its own `cargo fmt --manifest-path ... -p ... -- --check` invocation to
bound Windows command-line length while preserving Cargo target discovery and
rustfmt configuration. A failed formatter fails the gate without editing files.
Pre-commit checks similarly batch selected owners individually and still check
every source in each selected standalone fixture.

## CI plan commands

```bash
cargo xtask ci-plan full
cargo xtask ci-plan diff --base <sha> --head <sha> --comparison merge-base
cargo xtask ci-plan diff --base <sha> --head <sha> --comparison direct
cargo xtask ci-plan full --shards 3
cargo xtask ci-plan semver --base <sha> --head <sha> --comparison direct
```

`full` includes every `workspace_member`, including `nebula-xtask` itself.
Metadata is loaded with `--locked`; a missing or stale lockfile is an error and
is never rewritten by either the planner or its workspace Cargo alias. `diff`
reads `git diff --name-status -z -M -C --find-copies-harder`, resolves each
changed path to the deepest package manifest directory, and adds every
transitive reverse workspace dependent. `merge-base` uses `base...head`;
`direct` uses `base head`.

A successful `ci-plan` command emits only compact schema-v1 JSON on stdout:

```json
{"schema_version":1,"scope":"full","reason":"full-request","count":1,"include":[{"package":"example-package","test_features":[]}]}
```

Entries are sorted by exact Cargo package name. `--help` and `--version` follow
Clap's standard successful human-readable stdout contract; invalid usage uses
stderr and Clap's exit code. A planner failure is nonzero, writes a diagnostic
to stderr, and emits no partial stdout. Plans are capped at 256 entries and
450 KiB. The byte cap leaves headroom for GitHub's UTF-16 output accounting
beneath the 1 MiB per-job boundary.

`--shards N` on `full` and `diff` groups the same entries into at most `N` test
jobs, balanced by `package.metadata.nebula.ci.test-weight` (default 1):

```json
{"schema_version":1,"scope":"full","reason":"full-request","count":2,"shard_count":2,"include":[{"shard":0,"packages":[{"package":"example-heavy","test_features":[]}]},{"shard":1,"packages":[{"package":"example-light","test_features":[]}]}]}
```

For a given `N`, set of packages, and set of weights, a package has the same
shard number in every plan, so `include` skips the shards that a diff leaves
empty. See [Quality gates](../../docs/QUALITY_GATES.md#metadata-driven-package-selection)
for why, and for how to choose a weight.

`semver` emits a separate schema-v1 plan. Sorted exact Cargo package names are
distributed round-robin across at most three deterministic, nonempty shards:

```json
{"schema_version":1,"scope":"diff","reason":"workspace-packages-changed","package_count":4,"shard_count":3,"include":[{"shard":0,"packages":["example-a","example-d"]},{"shard":1,"packages":["example-b"]},{"shard":2,"packages":["example-c"]}]}
```

An empty selection emits zero shards and skips the matrix. Otherwise,
`shard_count` is `min(3, package_count)`, giving one shard for one package, two
for two packages, and three for every larger selection.

It reuses the current checkout's Cargo-metadata ownership and reverse
dependency closure, then keeps packages whose `publish` policy is unrestricted
or names at least one registry and that declare a Cargo `lib` target. A mixed
library/binary package remains eligible; `publish = false`, `publish = []`,
binary-only, and proc-macro-only packages do not. Deletion keeps the generic
diff planner's conservative full-current-workspace policy.

The baseline is streamed from `git archive` into `tar` under a temporary
directory, without changing a worktree, and loaded with
`cargo metadata --no-deps --locked`. Every selected head package must exist in
that metadata under the same exact Cargo package name. A new or renamed
selected package fails without stdout; moved packages remain comparable. The
workflow checks for `tar` before planning and pins cargo-semver-checks 0.50.0.
That tool upgrade intentionally adopts the 0.50 lint catalog, so individual
findings are not promised to be bit-identical to 0.47.

For pull requests, the workflow checks the checked-out synthetic merge commit
at `github.sha` against the exact pull-request base SHA. This preserves merged
source semantics, so an addition made only on the base branch is not mistaken
for a package removed by the pull request. Each shard worker checks its package
names sequentially; the matrix therefore uses no more than three runners.

## Pre-commit fixture ownership

From the workspace root, request the separate pre-commit protocol with staged
workspace-relative paths (use `--` to preserve paths beginning with a dash):

```bash
cargo xtask pre-commit-plan -- crates/sdk/tests/fixtures/derive_consumer/src/main.rs
```

This command reuses Cargo workspace ownership, but does not expand reverse
dependents or change `ci-plan` v1 selection, scope, or schema. Its schema-v1
output has exactly these fields:

```json
{"schema_version":1,"packages":["nebula-sdk"],"standalone_manifests":[],"fixtures":[{"manifest_path":"crates/sdk/tests/fixtures/derive_consumer/Cargo.toml","owner":"nebula-sdk","test_target":"derive_external_contract"}]}
```

An isolated fixture with its own `[workspace]` declares its integration-test
harness in the fixture's manifest:

```toml
[package.metadata.nebula.fixture]
test-target = "derive_external_contract"
```

The owner is the deepest enclosing root-workspace member from Cargo metadata,
not a package name inferred from a directory or an arbitrary package chosen by
the declaration. An optional `owner` string is an assertion and must match that
derived owner. The declared `test-target` must exist as an integration-test
target in that owner's Cargo metadata. Unknown fields, malformed declarations,
owner mismatches, missing targets, unsafe paths, and ambiguous ownership fail
without partial stdout. Metadata is loaded only for the root workspace with
`--locked`; planning does not resolve isolated fixture dependencies.

Packages and manifest paths are sorted and deduplicated. Input is limited to
4096 paths; output to 256 total package/standalone/fixture entries and 450 KiB.
The hooks validate the version, exact fields, types, ordering, paths, and owner
references before starting checks. Non-Rust input does not start Cargo.

Formatting checks each selected owner and each complete standalone fixture,
including intentional compile-fail sources. Clippy checks selected owners, then
executes each distinct `(owner, test-target)` with nextest, one test thread and
`--no-tests=fail`. Ordinary standalone packages without a fixture declaration
retain direct `--manifest-path` formatting and strict all-target clippy checks.
No package/path allowlist decides selection.

A declaration and target existence establish structural routing, not semantic
coverage. The owner harness must prepare local dependencies, strictly lint and
execute positive probes, and assert the expected failures of negative probes.
Review must verify that the named harness really covers the declared fixture.
The SDK harnesses retain exact dependency/import restrictions and diagnostic
assertions; they patch the local SDK only in temporary fixture workspaces.

```bash
cargo nextest run -p nebula-xtask --test pre_commit --test pre_commit_plan -j 1
cargo nextest run -p nebula-sdk --test derive_external_contract --test public_perimeter_external_contract --test test_result_external_contract -j 1
```

The real CLI tests load Cargo metadata and cover owner derivation, target
validation, isolated paths with spaces, and the live SDK declaration inventory.
Recording-process hook tests separately verify command routing and propagation
of planner, formatting, and contract failures. Run Cargo-based suites serially
with other workspace Cargo jobs; a nested metadata process also needs Cargo's
workspace locks.

## Package metadata

A package that needs additional features only while running its tests declares
them in its own manifest, next to its share of a sharded test job:

```toml
[package.metadata.nebula.ci]
test-features = ["rotation"]
test-weight = 13
```

The `metadata.nebula.ci` table is strict: an unknown key, a value of the wrong
type, and a zero weight are errors, while metadata outside that table is
unaffected. Every test feature
must exist in that package's `[features]`. The planner loads Cargo metadata with
all features so optional dependency edges participate in reverse closure, but
resolved features never become test features implicitly.

Package-name lists are forbidden for **selection**. A consumer may still carry
an explicit, independent gate-policy list after selection. Pre-push does this
for the minimal no-default-feature surfaces of `nebula-resilience`,
`nebula-log`, `nebula-expression`, `nebula-credential`, `nebula-resource`, and
`nebula-storage`. Those policy names only add a gate to an already-selected
package and never change matrix membership.

## North Star gate registry

The versioned post-selection registry is
[`gates/north-star-v1.toml`](./gates/north-star-v1.toml), and its evidence
contract is
[`schemas/gate-evidence-v1.schema.json`](./schemas/gate-evidence-v1.schema.json).
The canonical multi-run shape example is
[`schemas/gate-evidence-v1.example.json`](./schemas/gate-evidence-v1.example.json).
Validate all three, including every checked-in workflow/job binding, with:

```bash
cargo xtask north-star-gates validate
```

Success emits one compact deterministic JSON line. A validation failure emits
no partial stdout. The validator requires exactly the ordered `NS01`–`NS22`
set, one accountable lead, typed thresholds, backend applicability,
version-matched evidence paths, an explicit current state with a bounded
reason, activation checkpoints, and existing required-CI job IDs. The manifest
itself is the sole repository authority for each gate's North Star wording and
mutable policy.

This registry is gate policy applied after package selection. It does not
derive, add, or remove Cargo packages, and `cargo xtask ci-plan` remains the
sole package selector. A required-CI binding names the stable job that owns the
future or active proof; it does not turn `red`, `partial`, or `missing` into a
passing claim. It validates checked-in workflow/job existence, not branch
protection or status-check ownership.

The command validates and compiles the schema with the official Draft 2020-12
implementation, then validates the canonical bounded multi-run example.
Schema v1 keeps the checked-in registry state as a conservative baseline and
rejects `state = "passed"`. Runtime-authority verification independently binds
the candidate to the current runner identity and recomputes its executable
semantic predicates. Only after every required artifact passes both stages does
the command emit the deterministic effective `partial` state for each covered
gate. It emits no effective-state result on failure.

## Runtime-authority observation admission

```bash
cargo xtask north-star-gates build-runtime-authority-bundle \
  --observation-root /retained/raw-reports \
  --artifact-root /immutable/runtime-authority \
  --expected-provenance /trusted/expected.json \
  --source-revision "$GIT_SHA" \
  --repository owner/repository \
  --workflow-path .github/workflows/test-matrix.yml \
  --job-id postgres-conformance \
  --run-id "$RUN_ID" \
  --run-attempt "$RUN_ATTEMPT" \
  --toolchain "rustc 1.100.0"

cargo xtask north-star-gates verify-runtime-authority \
  --artifact-root /immutable/runtime-authority \
  --expected-provenance /trusted/expected.json \
  --expected-provenance-sha256 "$TRUSTED_MANIFEST_SHA256" \
  --source-revision "$GIT_SHA" \
  --repository owner/repository \
  --run-id "$RUN_ID" \
  --run-attempt "$RUN_ATTEMPT"
```

The producer job converts its raw behavior reports into 25 backend-scoped
artifacts, records its own workflow and job identity in a provenance manifest,
and verifies the candidate before upload. The required `runtime-authority` job
downloads that immutable candidate and runs only the verifier; it does not
rebuild artifacts or rewrite their provenance. Artifact directories use
behavior names; legacy registry identifiers remain only inside the registry
identity field.

The verifier admits only provenance-bound artifacts and recomputes their
runtime-authority predicates from raw observations. Missing, malformed,
skipped, stale, or semantically failing evidence exits nonzero without a partial
result. A registry label alone does not establish its semantic oracle. A
successful result contains a stable ordered `effective_states` list. Each entry
is derived as `partial` only after the verifier proves that gate's complete
backend and case inventory. Runtime evidence alone never emits `passed`, which
also requires independently trusted policy provenance. The command covers the
runtime-authority gates recorded in the registry, including the activation and
remote-effect contracts; unrelated gates are outside this scope.

The producer supplies `expected.json` as a separate file outside the immutable artifact
directory in the retained candidate. This prevents artifact-path substitution; it is not an
independent attestation because both files come from the same job. The required
`--expected-provenance-sha256` authenticates the bounded manifest bytes before JSON
decoding. Supply that digest through the successful producer job output (the
workflow uses `needs.postgres-conformance.outputs.expected-provenance-sha256`),
never by hashing the downloaded candidate or reading a digest from it. This
establishes same-run producer integrity; it does not independently establish
producer honesty or trust in a PR-controlled semantic policy. The verifier compares the
recorded repository, revision, run, and attempt with its own runner context to reject cross-run
replay. Its closed object contains `provenance_version: 1`,
`registry_sha256`, `verifier_policy_sha256`, `input`, and `artifacts`. The verifier
policy digest is SHA-256 of the UTF-8 concatenation of
`nebula-runtime-authority-structural-policy-v1`, NUL,
`backend.rs`, NUL, `external_registry.rs`, NUL,
`runtime_authority/mod.rs`, NUL, `runtime_authority/bundle.rs`, NUL,
`runtime_authority/loader.rs`, NUL, and
`runtime_authority/json.rs`, followed by every semantic policy module in
deterministic module order, from the verifier's source revision. These are file
contents, not paths. `input` records the exact `source_revision` (40 lowercase
hex characters). Each artifact entry contains
`identity: {gate, backend}`, a relative `path`, `sha256`, and
`ci: {repository, workflow_path, job_id, run_id, run_attempt}`, and
`environment: {toolchain}`. The verifier does not claim database, fixture,
workload, or configuration identities that the raw producers do not report. Backend is one of
`in-memory`, `sqlite`, `postgresql`, or null for backend-independent diagnostic
observations. The runner must
retain this expected provenance from the same required producer execution as
the raw observations. The verification job rejects a missing or modified file.

Each observation file contains `observation_version: 1`, `verifier_policy_sha256`,
the same `identity`, `input`, `ci`, and `environment`, and `observations`. Each observation has
`case` and a nonempty `events` array. Presence and semantic qualification establish
admission; the assembler does not invent a producer disposition. Required case labels
come directly from the compiled registry: the eleven named persistence
behaviors and `clean` plus `populated-head` for ordered migrations;
other gates have one null-case envelope. Submitted pass flags and test counts
cannot qualify a gate. Every event payload is checked by its executable semantic
predicate after structural admission.

All 25 required gate/backend envelopes must be present exactly once. Files are
limited to 1 MiB; JSON is limited to depth 16, 256 items per collection, 4096 bytes
per string, and 16,384 values. Duplicate JSON keys, unknown fields, skipped/error
duplicate paths/cases, digest or provenance mismatches, links,
nonregular files, and path escapes are rejected. Inputs must remain immutable
for the duration of verification. Tests use explicitly synthetic events and
prove that a complete structural fixture still fails semantic qualification.

## Runtime-repair expected-RED verifier

The versioned expected-case policy is
[`gates/runtime-repair-red-v1.toml`](./gates/runtime-repair-red-v1.toml).
Validate its fixed profile/package/feature/binary identity, sorted canonical
Rust test paths, and kebab-case reason codes with:

```bash
cargo xtask runtime-repair-red validate-manifest
```

The active manifest names ten reached failures: first-party
C0/STARTKEY/cancellation reachability plus component-only C7 on their declared
backend sets. Setup-blocked cases are not represented as failures. The
path-unrestricted `.github/workflows/runtime-repair-red.yml` runs the serial,
retry-free `runtime-repair-red` nextest profile and passes its raw exit status
and JUnit path to:

```bash
cargo xtask runtime-repair-red verify \
  --nextest-exit-code 100 \
  --junit target/nextest/runtime-repair-red/runtime-repair-red.junit.xml
```

The bounded pull parser requires the exact manifest identities, one ordinary
test failure each, and one standalone `EXPECTED_RED:<reason-code>` marker from
captured stderr. Passes, skips, execution errors, timeouts, retries/reruns,
flaky outcomes, failure-body-only markers, missing/extra/duplicate identities,
malformed aggregate counts, an empty active set, or any exit other than
nextest's raw test-failure status 100 are rejected.

## Conservative fallbacks

Missing diff SHAs select the full workspace. Invalid nonempty revisions are an
error. Copy detection considers unchanged sources, and both sides of rename and
copy records participate in ownership. Deletions, unknown/ambiguous ownership,
unresolved old rename owners, raw paths containing backslashes, bootstrap
changes, and excluded `crates/*/fuzz` paths select the full root workspace. The
fuzz packages remain outside this workspace and are not claimed as covered.
Known documentation, editor, and asset-only changes outside package
ownership can produce an empty diff plan. Package-local README, docs, and asset
changes select their owner and reverse dependents because they may be
compile-time inputs.

See [`docs/QUALITY_GATES.md`](../../docs/QUALITY_GATES.md) for the workflow and
local-hook consumer contract.

For Windows workflow-script tests, set `NEBULA_TEST_BASH` to the Git Bash
executable when the default `bash` resolves to WSL. Native Windows `jq.exe`
should run with `--binary` in that shell so its output uses the same LF line
endings as CI. A process-scoped PATH wrapper can select that tool mode without
changing the workflow scripts or their output assertions.
