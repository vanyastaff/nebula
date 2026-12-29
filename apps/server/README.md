# nebula-server

Composition-root binary for the Nebula API. Wires the `nebula-api` HTTP
surface to one of three ingress transports (`api`, `webhook`,
`realtime`, or `all`) and instantiates the currently configured runtime ports
(storage adapters, idempotency store, identity backend, tenant directory,
email transport, metrics + telemetry exporters). The tenant directory uses
the same selected SQLite or PostgreSQL backend as execution storage.
Startup does not create an organization, workspace, or privileged member;
durable tenants are provisioned explicitly through operator setup or bootstrap.

Linked plugin release selection is shared with the standalone worker through
`apps/deployment`. Both ordinary launch and the evidence profile use that
package's runtime assembly; the server does not depend on the worker executable
package. Ordinary launch serves HTTP and runs executions in one process.

Run the default profile locally with `task server:dev`, or set the three
variables it sets yourself. Without them startup stops: outside development
mode `API_JWT_SECRET` and `NEBULA_CRED_MASTER_KEY` are required, and the worker
artifact digest is always required.

```bash
export NEBULA_ENV=development              # dev JWT secret; admits the dev key
export NEBULA_CRED_DEV_KEY=1               # fixed insecure credential key
export NEBULA_WORKER_ARTIFACT_SET_DIGEST=0000000000000000000000000000000000000000000000000000000000000000
cargo run -p nebula-server                       # NEBULA_TRANSPORT=all: REST + webhooks
cargo run -p nebula-server -- --transport api    # REST only
cargo run -p nebula-server -- --transport webhook
cargo run -p nebula-server -- --transport realtime
```

`nebula-server --help` and `--version` work without deployment configuration.
Argument errors are reported before telemetry or database initialization.
Credential keys, worker artifact identity, tenant bootstrap settings and the
selected bind-address override are checked before opening deployment storage.
Identity follows `API_EXECUTION_BACKEND` and reuses the admitted deployment pool.
PostgreSQL HTTP replay also requires that deployment backend. Incompatible replay
selection and the removed `API_AUTH_BACKEND` variable fail before storage creation;
these adapters never open independent connections from `DATABASE_URL`.

Deployment configuration lives in environment variables; the
canonical registry is `crates/api/src/config/env.rs`. The composition
root selects concrete ports. Serving and operator setup share the deployment
database opener and storage-selection parser.

HTTP shutdown gives handlers and response connections one ten-second drain
budget. An unfinished handler or streaming response makes shutdown fail rather
than report a clean exit. Credential and reservation owners are cleaned up before
that error returns; their cleanup is separate from the HTTP budget. Pool cleanup
has a five-second limit so a connection retained by a timed-out handler cannot
hide the original failure indefinitely. The process
supervisor still needs an overall termination deadline. A timed-out HTTP drain
does not assert that every connection task has already stopped.

## Changing the build

`NEBULA_WORKER_ARTIFACT_SET_DIGEST` names the build. Give every release its own
value: an execution belongs to one build at a time, and only a worker of that build
runs it. Workers of two builds with one value take each other's executions, and
fail those that they cannot run.

An active workflow needs no new activation after an upgrade or a rollback. The
first start on another build compiles the activated version again and remembers
the result. A workflow does need one in these cases:

- a component has another major version (before 1.0, another minor one);
- an action has other effects, a new output, a changed result or another slot, or a
  credential signs in another way;
- the build cannot read what a newer one saved. This can happen after a rollback.

A workflow that no longer fits has to be changed before it is activated:

- a component is gone, or no longer takes what the workflow gives it;
- a node or trigger asks for a version (`interface_version`) and the build has another
  major one (before 1.0, another minor one);
- the workflow, saved together with the forms of its components, is too large.

To find these workflows after an upgrade, read the list of workflows of each
workspace: their `state` is `needs_activation`. `errors` names the first three places to
check; read the workflow itself (`GET .../workflows/{wf}`) for all of them. Neither read
starts anything. An activation publishes what was saved last. If the workflow `has_draft`,
that is the draft: look at `GET .../workflows/{wf}/active` for the version in use, and
`DELETE .../workflows/{wf}/draft` if the draft is not to be published.

Their starts answer 422 `workflow-incompatible-build` with all of these places,
and the log has a warning `workflow does not carry over to this build`. Where the
workflow no longer fits, the answer names only those places, so look at the other
components that it uses too. A webhook answers 500, and most providers send such a
call again. An event that arrives from a resource waits about a day for the
activation.

If an action has a new major version, the read of the workflow has its nodes in
`outdated_nodes`. Where `can_upgrade` is `true`, the author of the action has said what
became of the older parameters: `POST .../workflows/{wf}/nodes/{node}/upgrade` with
`{"expected_revision": ..}` shows the new parameters and what is left to fill in, and saves them
with `"apply": true`. A `to_version` beside it, taken from that answer, makes sure that the server
is still the one that you asked. After that, activate the workflow.

Move first: an activation does not change parameters, so a node that was not moved runs with the
older ones, or is refused if they do not fit. It stays in `outdated_nodes` for as long as the
steps would change it or have something for a person to look at. If you have filled in the new
form by hand, say so with `"from_version"` set to the version of the server, `"apply": true`: the
parameters stay as they are.

The server knows the version of a node from the last activation in which it was enabled, also if
the workflow was turned off after that, unless a server of version 0.46 or older turned it off.
Other nodes are not in `outdated_nodes`, except those that have a `form_version` from their editor
or ask for an `interface_version`. To move one, name the version for which it was filled in, for
example `"from_version": "1.0.0"`.

A server of version 0.46 or older does not have this and accepts an `interface_version` only if
it has exactly that version, so a workflow that was activated with a newer one of the same major
version is refused there.

Version 0.45 and older do not know drafts. They show the activated version instead, and a
save or an activation there replaces the draft, without a conflict. So do not edit
workflows while a server of such a version still answers. Before a rollback to one,
activate the drafts or keep a copy of them.

An execution that was running or waiting on the old build goes on under the new one,
if its workflow would start there. A worker of the new build takes it over when
something has been due for it for a minute, such as a timer or an answer, and no
worker of the old build has come. On PostgreSQL the workers of both builds can run
side by side; the old ones finish their executions. Version 0.44 does not record when a
worker lets an execution go, so the new build may take over at once what a worker of 0.44
was working on when it stopped.

An execution stays with the old build in the cases above, and also if a node is in the
middle of its work: it has made a call or finished a step, does not only wait for a timer
or a signal, and the new build has any other version of its action or of a resource that
it uses. `GET .../executions/{exec}` names the reasons in `blocked_by`. The log has a
warning `an execution waits for a worker of the build that it belongs to`, but only once
something is due for the execution. So read the unfinished executions before you remove
the old build for good.

To finish such an execution, run a worker of the old build again. Or cancel it, which a
worker of any build can do, activate the workflow again if its `state` asks for it, and
start it. If the read of an execution answers 500 because this build cannot read its saved
state, only a build that can read it finishes or cancels it.

A rollback carries executions back in the same way, but only to a build that can do this
too. Version 0.44 and older can not: the executions that a newer build took over stand
still there, and cannot be cancelled, until the newer build runs again.

## Offline first owner

Run setup with operator access to the deployment database, before opening signup
or starting other writers. The same commands work in a native process or through
`docker exec -i` in a locally or remotely operated container. Use the same database
configuration and mounted data directory as the server. Desktop lifecycle ownership
is independent of whether the server runs natively or in Docker.

```bash
export API_EXECUTION_BACKEND=sqlite
export API_EXECUTION_DB_PATH=/path/to/nebula.db
read -r -s -p 'Initial password: ' owner_password
printf '%s' "$owner_password" | nebula-server setup begin \
  --email owner@example.test --display-name Owner --organization-name Workflows
unset owner_password
nebula-server setup status
nebula-server setup resume
```

PostgreSQL uses `API_EXECUTION_BACKEND=postgres` and the deployment's `DATABASE_URL`
with a PostgreSQL-enabled binary. Setup needs neither mail, HTTP/JWT configuration,
credential encryption keys, worker artifacts nor cloud access. It does not start a
listener. Serving still has its own required configuration and runtime prerequisites.

The password is one UTF-8 value from piped stdin, at most 4096 bytes; a final newline
is removed, other spaces are preserved. Terminal input is rejected to avoid echo.
Do not place passwords in command arguments, exported variables or shell history.
The example reads into an unexported shell variable and clears it immediately.

`begin` creates an unverified account, then an organization, its default workspace,
and the organization-owner grant. Ordinary password login works without mail; setup
does not fabricate email verification or issue a session. Identity and tenant writes
commit separately. After interruption, `resume` uses only the saved command and never
replaces the password. `status` admits and updates the database catalog, then reports
`available`, `sealed`, `pending`, `owner-unavailable`, `accepted`, or `conflict`.
Here `accepted` proves historical completion, not current access: replay never
restores removed tenants, revoked grants or deleted accounts. A missing/archived
account before acceptance prevents granting ownership. Repeated `begin` is rejected.

Existing deployments are sealed by migration 0010; ordinary account creation also
permanently closes first-owner enrollment. This creates an organization owner, not a
global server administrator. It is an operator command, never a public first-visitor
HTTP endpoint. Stop older writers before upgrading; mixed-version writers are not
supported. Setup is not a migration/import or recovery mechanism for existing users.

The credential types a server runs are the ones its frozen plugin set contributes;
composition lists none of its own. Credential composition exports their catalog
before starting runtime maintenance. A type the freeze refuses or a schema that
cannot be exported is a typed bootstrap error; no partial catalog or permissive
schema is served.

## Runtime-repair RED profile

The non-default `runtime-repair-red` feature opens the app-owned
**first-party RED conformance profile (evidence-only; non-deployment; non-SDK)**.
It is an internal evidence fixture in the existing `nebula-server` package,
not a supported deployment root or SDK/embedding surface. Ordinary server
launch remains environment-driven; the profile uses only its closed explicit
preset and never mutates process-global environment, installs telemetry, or
handles OS signals.

The profile pre-binds loopback port zero, composes API and the core-flavor
worker from views over the exact same in-memory core, SQLite pool, or
PostgreSQL pool, and supervises the HTTP and durable worker siblings under
one cancellation token. A third supervised, authority-free observer maps only
typed execution/node lifecycle facts into a state-carrying registry. Scenario
code can await `NodeStarted`, durable `NodeParked`, `NodeWaitCompleted`, and
terminal success/failure with a bounded timeout and no polling or sleeps. The
registry has a fixed distinct-fact ceiling; a new fact beyond it fails the
observer and cancels the supervised profile instead of growing without bound.
The same `ManualClock` exposed through evidence controls is injected into the
sealed workflow engine. Its opaque lifecycle still exposes only address,
readiness, shutdown, and join; observation waits remain on the retained
harness controls. Current product behavior is deliberately preserved: REST
start writes the `ControlQueue`, while the worker claims exact-flavor commands from it. The
profile does not bridge that gap or invent a failing sentinel. Genuine
first-party durable-wait scenarios therefore reach a bounded lifecycle observation and
fail with `durable-wait-control-path-disconnected`; keyed acceptance independently exposes duplicate
same-fingerprint starts, while cancellation reachability exposes immediate API
terminalization. The same-processor claim-generation fixture is deliberately labeled
component/storage evidence rather than product-root proof.

File-SQLite configuration retains one opaque path across repeated
`harness.launch()` calls. A recovery scenario must shut down and join the first
handle before launching the same retained harness again. Join drains every
supervised component and explicitly closes the actual shared SQLite pool (or
selected PostgreSQL pool) before it completes. The real integrity test performs
launch → shutdown/join → relaunch on one retained file-SQLite harness. The
standalone marker method remains only a low-level file/pool persistence check;
it does not claim worker crash recovery. InMemory is intentionally reconstructed
per launch and is not a restart-durability lane. Selecting PostgreSQL first
requires a live connection/version probe and fails instead of skipping or
substituting another backend.

Evidence artifacts accept only a closed enum of structured references, counts,
and fixed-width digests. Secret-bearing and raw-business-payload
classifications are rejected before an artifact entry can be constructed; no
caller-provided text or arbitrary payload is retained or printed by `Debug`.

The worker runtime owns its durable timer scanner through an abort-on-drop
handle and propagates scanner join failures to its supervisor. An execution that
waits for 5 seconds or longer is `paused` and takes no worker slot meanwhile. HTTP, the worker
pull loop, and lifecycle observer are also owned and joined. Forced shutdown
still needs an external process deadline; this ownership does not prove that
non-yielding tasks or every borrowed connection have stopped.

Run the passing infrastructure-integrity slice independently:

```bash
cargo nextest run -p nebula-server --features runtime-repair-red \
  -E 'test(/integrity_tests/)'
```

## Tenant membership and credential authority

The default server wires organization lookup, workspace lookup, and membership
authorization to one apps-owned adapter over the selected storage backend. The
SQLite and PostgreSQL projections reuse the execution database pool; the memory
profile uses one shared `InMemoryIdentityDirectory`. Tenant changes are visible
to RBAC and the credential authority through the same durable source.

Composition never creates an implicit owner or tenant. A fresh database has an
empty directory until explicit operator provisioning: `setup begin` creates the
first account and tenant as described above, while the older environment-driven
bootstrap provisions a tenant for an existing verified account. Missing membership
denies access, while storage and malformed-data failures remain redacted as 503.

Bootstrap is opt-in and runs before the HTTP listener starts. Set all eight
variables or none of them:

| Variable | Meaning |
|----------|---------|
| `NEBULA_BOOTSTRAP_ORG_ID` | Stable `org_<ULID>` identifier. |
| `NEBULA_BOOTSTRAP_ORG_SLUG` | Valid organization slug. |
| `NEBULA_BOOTSTRAP_ORG_NAME` | Organization display name. |
| `NEBULA_BOOTSTRAP_ORG_PLAN` | Initial plan identifier. |
| `NEBULA_BOOTSTRAP_WORKSPACE_ID` | Stable `ws_<ULID>` identifier. |
| `NEBULA_BOOTSTRAP_WORKSPACE_SLUG` | Valid workspace slug. |
| `NEBULA_BOOTSTRAP_WORKSPACE_NAME` | Default workspace display name. |
| `NEBULA_BOOTSTRAP_OWNER_USER_ID` | Existing `usr_<ULID>` identity with verified email. |

Bootstrap requires a durable deployment (`API_EXECUTION_BACKEND=sqlite` or
`postgres`), whose database also holds identity. The process-local memory
backend starts empty and cannot contain a pre-existing verified owner before
the listener starts, so enabling bootstrap with it fails during startup.

For this bootstrap path, create and verify the owner in the deployment database
first. Offline first-owner setup does not require verification and does not use
these environment variables. Environment-driven bootstrap at startup writes
the organization, default workspace, `OrgOwner` membership and a
permanent request receipt in one storage transaction. Restarting with exactly
the same values acknowledges historical acceptance; it does not assert present
membership or recreate an archived/purged tenant. Partial configuration, changed
request values, pre-existing partial state, an unknown owner, or an unverified
owner aborts startup. Replay never restores a removed or downgraded membership.

Migration 0009 seals organizations already present without inventing their
original provisioning request. Stop older server/worker processes before upgrading;
mixed versions do not share this receipt protocol. Remove `NEBULA_BOOTSTRAP_*`
settings for those organizations before upgraded startup. Their data and ordinary
access are preserved.

## Webhook credential bridge

`nebula-api` exposes only the object-safe, credential-neutral
`WebhookSecretResolver` bootstrap port. The first-party adapter lives in
`apps/server/src/webhook_credential_resolver.rs`: it resolves a credential
through the shared `CredentialService`, enforces the activation row's tenant
scope, and converts stored `whsec_` material to raw HMAC bytes. Its failures
cross the API port as a closed, secret-free classification; credential or
provider error text is never forwarded to API logs or problem responses.

The `all` and `webhook` transports mount webhook ingress and attach what
registration needs: the first-party provider factories and a context factory
that builds each trigger context from its activation row. Trigger rows and the
capability tokens minted at activation are stored on the selected execution
backend, and routing is keyed by the stored token hash. Before serving, the
process routes every active activation in that database, and it repeats the
pass every 30 seconds, so a registered webhook keeps its URL across restarts
and an activation registered on another replica routes here within that
interval. `API_WEBHOOK_BOOTSTRAP_FROM_STORAGE=false` turns both passes off.
Registration itself needs the webhook transport, so it answers 503 on the
REST-only `api` transport.

Webhook registration still generates and returns the one-time `whsec_` value
inside the HTTP boundary. That generator is API-private and is not a public
credential-runtime or integration surface.

## Execution-store backend

The server's execution engine (workflow execution rows, control queue, journal)
uses SQLite by default, or PostgreSQL when explicitly selected. Memory adapters
are internal test/reference implementations and cannot be selected for deployment.

`--execution in-process` (default, also `NEBULA_EXECUTION=in-process`) starts the
execution worker on the same admitted pool and exact linked release as HTTP.
The server waits for worker startup admission before serving requests and fails
if that mandatory runtime fails. Admission confirms installed supervised loops;
it does not claim the initial recovery sweep has completed or ongoing DB health.

`--execution separate-workers` requires PostgreSQL and leaves command consumption
to independently supervised workers. This selection is independent of native or
Docker launch and local or remote endpoint location. It does not discover whether
an external worker is currently available.

### Behaviour contract

| `API_EXECUTION_BACKEND` | Store | When to use |
|-------------------------|-------|-------------|
| **unset** / `sqlite`     | WAL-mode SQLite file | Single-process deployment with in-process execution. State survives restart. |
| `postgres`              | PostgreSQL (build with `--features postgres`) | Multi-process or multi-host production. State is shared across all replicas that point at the same database. |

Without an explicit `API_EXECUTION_BACKEND`, serving and operator setup open the
same SQLite file. `memory` is rejected before creating storage.

### Env vars

| Variable | Type | Default | Notes |
|----------|------|---------|-------|
| `API_EXECUTION_BACKEND` | enum | `sqlite` | Case-insensitive: `sqlite`, `postgres`. |
| `NEBULA_EXECUTION` | enum | `in-process` | `in-process` or `separate-workers`; CLI `--execution` takes precedence. |
| `NEBULA_HTTP_PRIVATE_NETWORK` | enum | `deny` | `allow` lets `http.api` and `ai.model` resources connect to private, loopback and link-local addresses, so everyone who may create a resource reaches the network the worker runs in. Read by `nebula-worker` too. |
| `NEBULA_POSTGRES_PRIVATE_NETWORK` | enum | `deny` | The same for a `postgres.database` resource. Read by `nebula-worker` too. |
| `NEBULA_CRED_CALLBACK_URL` | URL | unset | Where GitHub, Google, Microsoft and Slack send the browser after a login: a page of the client application that passes `code` and `state` to `resolve/continue`. `https`, or `http` on a loopback host. Register it with the application at each service. Unset, a login of those credential types fails with `oauth.callback_url_not_configured`; the `oauth2` type has the address in its form. |
| `API_EXECUTION_DB_PATH` | string | `nebula-server-execution.db` | SQLite only. Path relative to the working directory. |
| `DATABASE_URL` | string | — | Postgres only. Standard sqlx DSN (`postgres://user:pass@host/db`). Required when `API_EXECUTION_BACKEND=postgres`. |
| `API_EXECUTION_MAX_CONNECTIONS` | integer | `8` | Postgres only. Size of the one pool every store, the control consumer and HTTP handlers share; 1 to 1000. |
| `API_EXECUTION_RETENTION` | duration | unset (keep forever) | How long a finished execution is kept; see [Execution retention](#execution-retention). |

### Execution retention

Finished executions are kept forever unless `API_EXECUTION_RETENTION` is set. With
a value such as `30d` (a whole number with `s`, `m`, `h` or `d`, from `1h` to `36500d`), the
server deletes every execution that finished (`completed`, `failed`, `cancelled`,
`timed_out`) more than that long ago, together with its journal, node results,
checkpoints, queued control commands, resume tokens and start reservations. It
sweeps once at startup and then hourly, in batches of 500 executions, across every
tenant. Executions that are still running, paused or waiting are never deleted, and
neither is one still holding a workflow revision in an unexpired rollback window.
`0` or unset turns the sweep off; a malformed, shorter or longer value stops startup.

A deleted execution no longer appears in history, and a start replayed with its
`Idempotency-Key` after that point starts a new execution, so keep the retention
longer than `API_IDEMPOTENCY_TTL_SECS`.

### NodeResult and Checkpoint stores

`NodeResultStore` follows the execution backend (`SqliteNodeResultStore` or
`PgNodeResultStore`, migration `0013_node_results.sql`): node outputs, typed node
results and workflow inputs are rows beside their execution, survive a restart, are
shared by every server and worker on the same database, and are purged with the
execution. The authoritative execution state remains the `ExecutionStore` row.

Webhook trigger configs (`TriggerStore`) follow the execution backend as well
(`SqliteTriggerStore` or `PgTriggerStore` over the `triggers` table), so they survive
a restart and every replica on one database serves the same triggers.

`CheckpointStore` follows the execution backend (`SqliteCheckpointStore`,
`PgCheckpointStore`, or the in-memory reference model sharing the in-memory
execution store): iteration checkpoints of journaled stateful actions are fenced by
the execution lease, so they live beside the execution row (`0004_executions.sql`).

### Example: SQLite single-process production

```bash
API_EXECUTION_BACKEND=sqlite
API_EXECUTION_DB_PATH=/var/lib/nebula/execution.db
```

### Example: Postgres multi-process production

```bash
API_EXECUTION_BACKEND=postgres
DATABASE_URL=postgres://nebula:secret@db.internal/nebula_prod
```

Build with the `postgres` feature:

```bash
cargo build --release -p nebula-server --features postgres
```

## Identity backend and Plane-A OAuth

`API_EXECUTION_BACKEND` selects the deployment database for execution, tenancy,
credentials and Plane-A identity. Identity is derived from the admitted database;
there is no independent identity-store selector. Remove `API_AUTH_BACKEND` from
existing configuration: setting it is an error, even when its value matches the
deployment backend. The diagnostic never repeats the submitted value.

PostgreSQL identity shares the admitted deployment pool. Missing feature support
or unavailable storage aborts startup without a memory fallback. SQLite uses its
existing pool and persists users, sessions, PATs, MFA and OAuth state in the
deployment file. `setup begin` and subsequent ordinary server startup therefore
use the same identity database when given the same deployment configuration.
Startup authenticates stored identity envelopes before exposing the backend;
explicitly configured old keys permit rotation, never plaintext adoption.
Offline first-owner enrollment is available through `setup`; serving defaults
to the in-process execution runtime.

| `API_EXECUTION_BACKEND` | Identity backend | Durability |
|--------------------|------------------|------------|
| **unset** / `sqlite` | `DurableAuthBackend` with SQLite persistence | Identity survives restart in the execution deployment file; shares its pool and shutdown |
| `postgres` | `DurableAuthBackend` with PostgreSQL persistence (build with `--features postgres`) | Users, sessions, PATs, verification/OAuth state, and external identity links survive restart and share the admitted deployment pool |

### PostgreSQL identity-authority upgrade runbook

The release containing Postgres migration `0038` is an intentional coordinated
cutover; mixed old/new auth nodes are unsupported.

1. Stop or drain every old auth writer. Take and inventory the required
   pre-upgrade backup, then treat that backup and its WAL as plaintext-MFA
   sensitive material.
2. Configure one stable base64 AES-256 `NEBULA_CRED_MASTER_KEY` (or explicitly
   opt into the insecure local-only `NEBULA_CRED_DEV_KEY=1` policy, which is
   refused unless `NEBULA_ENV` is `development`, `dev` or `local`). Run
   `task db:migrate`; the server-owned operator first attempts catalog-only
   admission, then falls back only from a typed configuration rejection to
   credential-owner deep admission. It closes the general pool before that
   fallback, and every failure is closed and redacted. All schema changes come
   from immutable numbered migrations.
3. Start the new server. Before `DurableAuthBackend` is exposed, the startup
   migrator serializes replicas with an advisory lock, converts canonical
   historical TOTP seeds in bounded CAS batches, authenticates active and
   pending envelopes with user/purpose-bound AAD, and fails closed on a safe
   reason plus truncated owner correlation.
4. Expect every pre-upgrade browser session to be invalidated. Migration
   `0038` discards raw stored cookie bearers and the new runtime persists only
   domain-separated SHA-256 lookup digests; users must authenticate again.
5. After convergence, test backup restore into an isolated environment. Expire
   or quarantine pre-migration backups, WAL archives, snapshots, and replicas
   under the incident-retention policy. Live-row encryption does not erase
   plaintext from those historical media.

### Credential master-key rotation runbook

`NEBULA_CRED_MASTER_KEY` is the current base64 AES-256 key. Every new or
updated identity secret and credential payload is encrypted with this key.
`NEBULA_CRED_LEGACY_MASTER_KEYS` is an optional comma-separated list of at
most eight base64 AES-256 keys. Legacy entries are decrypt-only: they can open
matching historical envelopes, but every replacement or ordinary write uses
`NEBULA_CRED_MASTER_KEY`. Startup rejects malformed, duplicate, current-key,
or over-limit entries instead of silently dropping them.

Credentials written by the historical pre-guard envelope format can carry an
empty key ID. Set `NEBULA_CRED_LEGACY_EMPTY_ID_MASTER_KEY` to the one base64
AES-256 key that produced those rows. This explicit decrypt-only alias applies
only to credential envelopes; Plane-A identity envelopes always require a
non-empty key ID. Remove the alias after those credential rows and retained
recovery media have converged.

Use a two-stage rolling deployment so old and new replicas can read each
other's writes during the cutover:

1. Generate the new key and retain the old key. First roll out the old key as
   `NEBULA_CRED_MASTER_KEY` while adding the new key to
   `NEBULA_CRED_LEGACY_MASTER_KEYS`, together with any older keys still needed.
   Complete this bridge rollout on every replica before changing the writer
   key.
2. Roll out the new key as `NEBULA_CRED_MASTER_KEY` and move the old key into
   `NEBULA_CRED_LEGACY_MASTER_KEYS`. During this mixed-key window, every
   replica can decrypt both generations while each replica writes only with
   its configured current key. The server and first-party worker must receive
   the same current and legacy configuration.
3. Drain every bridge replica that still writes with the old current key, then
   run one final new-key server startup convergence before verification. This
   ordering prevents an old Plane-A writer from reintroducing an old-key MFA
   envelope after another replica's startup migrator has passed it. Migrate
   and verify all live rows under the new key. Plane-A startup
   convergence re-encrypts admitted identity envelopes. Plane-B credential
   reads are side-effect free; a supported credential mutation writes the
   replacement with the current key. There is no automatic credential
   re-encryption scanner, so operators must plan and verify this convergence.
4. Test restores of every retained backup, snapshot, replica, and WAL recovery
   set that can contain old-key envelopes. Keep the old key available to those
   restore environments until their rows are migrated, or until the media is
   expired or quarantined under the retention policy.
   The operation ledger seals the request of an effect without a known answer
   under the same keys and never re-seals it. Such requests go away as their
   effects are answered or their executions deleted;
   `SELECT count(*) FROM operation_ledger WHERE open_request IS NOT NULL AND
   prepared_at < '<cutover>'` counts what still needs the old key.
5. Remove the old key from `NEBULA_CRED_LEGACY_MASTER_KEYS` only after no live
   row and no retained recovery material requires it, then complete that
   configuration rollout on every replica. Never delete old key material
   earlier: removing it makes any remaining envelope permanently unreadable.

The composition root also owns the only supported Plane-A OAuth runtime
lifecycle:

1. It loads and validates the credentials-only Google/GitHub.com provider set
   and canonical `API_PUBLIC_URL`. `ApiConfig` owns those `SecretString`s only
   during this boot phase.
2. `OAuthIdentityRuntime::from_config` returns `None` for an empty provider set;
   no OAuth HTTP client or egress capability exists in that process.
3. A non-empty set is moved out of `ApiConfig` into exactly one opaque runtime
   before selecting the admitted deployment's identity adapter. The router
   config retains an empty OAuth map; the selected backend receives the same
   `Arc`, and no backend constructs a client or retains raw/duplicate provider
   secrets.

The runtime fixes the production egress policy: rustls HTTPS only; redirects,
retries, and proxies disabled; every literal/DNS address must be globally
routable; reqwest receives only the exact validated answers. It also owns the
Google discovery cache/singleflight, outbound semaphore, and 30-second
per-operation network deadlines; every callback stage reuses its one original
deadline. It also owns bounded zeroizing provider buffers and the opaque
bearer-token capability. There is no public raw-client or custom-cfg escape
hatch.

Credential OAuth refresh uses the same credential-owned endpoint and
global-unicast address policy through a separate private server adapter.
Its reqwest client is likewise rustls/HTTPS-only with redirects, retries,
referer propagation, Hickory fallback, and implicit system proxies disabled.
The custom resolver rejects empty, excessive, non-global, and mixed DNS
answers, then returns that exact validated set to reqwest's connect path.
Provider-required endpoint queries are retained but the endpoint, response
body, request/response DTOs, and transport errors have constant redacted
diagnostics. The application-owned accumulated response buffer is zeroized on
every success and failure path; reqwest/rustls necessarily retain their own
short-lived transport buffers outside this type-level guarantee.

Provider configuration is opt-in only through
`API_AUTH_OAUTH_{GOOGLE,GITHUB}_{CLIENT_ID,CLIENT_SECRET}`. Either variable
declares the profile; an incomplete pair aborts startup. Google discovery URL,
issuer and scopes plus GitHub.com endpoints/scopes are fixed by the runtime.
Microsoft, generic OIDC, GitHub Enterprise Server, endpoint/scope/auth overrides,
and operator JWKS abort startup with a secret-free error. GitHub.com uses fixed
`client_secret_post`; Google prefers discovered `client_secret_basic`, falls
back to Post, and uses the OIDC Basic default when metadata omits the field.
Basic credentials are form-encoded component-wise before the colon/Base64 step.
An undeclared admitted provider remains an honest 503.
OAuth start and callback traffic must use the authority configured by
`API_PUBLIC_URL`; proxies must preserve that public `Host`. Start sets an
opaque per-flow `__Host-` transaction cookie and callback requires the exact
cookie before state consumption or provider egress. Browser clients therefore
need a same-site, cookie-preserving start request; non-browser clients must
retain and replay the matching `Set-Cookie`. A start request carrying eight
Nebula transaction-cookie names is rejected with 429 before state creation;
this is a request-local Cookie-header bound, not a globally atomic browser
quota. The independent hard admission gate permits at most 10,000 live OAuth
states per Memory process or shared SQLite/PostgreSQL deployment; full or contended
admission returns 429 without state, PKCE, or cookie creation.

Callback persistence and network work are deliberately separated: matching
state is consumed atomically first, provider egress runs without database locks,
then the finalizer atomically decides local identity/session state. Email never
authorizes an implicit account link; collision returns 409 and no session. A
valid provider-error callback consumes state without egress and returns a fixed
401. A valid new identity without a policy-acceptable verified email returns
403 and writes no link/session; provider transport/non-success or malformed
identity payloads remain 502. If the authoritative linked user has MFA enabled,
the finalizer atomically stores an opaque challenge plus MFA-required outcome
and the callback returns
202 without session/CSRF material; `/auth/login/mfa` completes the login.
See `crates/api/README.md` for the full provider matrix and redirect URI shape.
This is identity OAuth (Plane A); integration credential acquisition (Plane B)
continues through the universal `resolve` / `resolve/continue` contract once
tenant membership authority is provisioned. The default binary resolves that
authority through the selected execution storage backend described above.

## Credential persistence backend

Plane-B credentials live in the deployment database the execution backend
selects (`API_EXECUTION_BACKEND`), beside tenancy: a credential and a pending
interactive flow belong to a live workspace and are purged with it. There is no
separate credential database.

| `API_EXECUTION_BACKEND` | Credential database | Deployment |
|-------------------------|---------------------|------------|
| **unset** / `sqlite` | the `API_EXECUTION_DB_PATH` file | Durable single process |
| `postgres` | `DATABASE_URL` (build with `--features postgres`) | Shared multi-replica production |

The credential store opens on the execution backend's own pool — there is no
second pool on the deployment database and no credential-specific pool size —
and runs the same schema admission on it. Startup diagnostics expose only the
backend class and closed error taxonomy—database URLs, credentials, and
tenant-specific paths are never logged.

Plane-B credential persistence and refresh coordination share that deployment
pool for every backend. The server creates a unique
`nebula-server:<uuid>` replica identity on each process start and retains one
credential lifecycle runtime until `serve` exits. It immediately reclaims stale
claims at startup and scans backend-clock expiry pages for refresh work using
bounded pagination and concurrency. Every due candidate is rechecked against
current state and passes through the existing durable cross-replica claim before
provider egress. Expired pre-provider claims may be reclaimed; expired
`RefreshInFlight` claims remain durable
`OutcomeUnknown` poison, are accounted exactly once, and never become
replayable merely because TTL elapsed. There is no in-memory claim fallback in
the production composition. The lifecycle runtime binds scheduler and recovery
counters to the server's shared metrics registry. Their labels are closed
outcome classes only: no tenant, credential, provider, or replica identifiers
enter the metrics cardinality boundary.

Interactive credential pending state uses that same admitted credential pool
and the same current/decrypt-only keyring as credential material. SQLite flows
therefore survive a server restart, while PostgreSQL flows can continue on any
replica connected to the credential database. Pending bearer tokens are stored
only as digests; the state envelope is encrypted and bound to credential kind,
owner, session, and expiry. A binding failure leaves the row available for the
matching callback, while a successful callback consumes it atomically.

The server composition regression
`oauth_acquisition_continues_once_after_restart_and_projects_after_reopen`
starts authorization-code acquisition through the controller, drops and
reopens the file-SQLite runtime, rejects a wrong authentication binding,
completes exactly one TLS token exchange, rejects callback replay, and projects
the encrypted credential after another reopening. It verifies composition
recovery; it does not simulate a process crash or PostgreSQL failover.

```bash
cargo nextest run -p nebula-server -E 'test(oauth_acquisition_continues_once)'
```

## Email delivery (SMTP)

The API needs an `EmailPort` to ship sign-up verification and
password-reset links. `nebula-api` ships the trait + a dev-only
`EchoSink` that buffers messages in-process so the local-first boot
path requires no SMTP server. The production transport
(`apps/server::email::SmtpEmailPort`, backed by `lettre = "0.11"`) is
wired here.

### Behaviour contract

| `API_SMTP_HOST` | Resulting port | When to use |
|-----------------|----------------|-------------|
| **unset**       | `EchoSink` (dev) | Local development, in-process tests. Messages are visible via the in-memory backend's `emails()` accessor. |
| **set + valid** | `SmtpEmailPort` | Production. Verification mails actually leave the process. |
| **set + invalid** | startup error (`TransportInitError::SmtpEmailPortInit`) | Fail-CLOSED. An operator who asked for SMTP and got the config wrong sees the error at boot, not as a silent fallback to `EchoSink` that would swallow auth mails. |

The same `Arc<dyn EmailPort>` is shared between `AppState::email_port`
and the selected `AuthBackend`, so forward-compat non-auth consumers
(org invitations, billing notices) inherit the transport without extra
wiring.

### Env vars

All keys are prefixed with `API_SMTP_`. `API_SMTP_HOST` is the
sentinel: present means the operator wants SMTP, absent means
`EchoSink`. Validation is fail-closed; the table below lists the
strict-on-startup checks.

| Variable | Type | Default | Validation |
|----------|------|---------|------------|
| `API_SMTP_HOST` | string | — (none → EchoSink) | Non-empty when present. |
| `API_SMTP_PORT` | u16    | `587` | Parsed by `u16::from_str`. |
| `API_SMTP_FROM` | string | — | Required when `API_SMTP_HOST` is set. Must contain `@`. Becomes the canonical `From` header for every outbound mail (a handler cannot smuggle a different sender). |
| `API_SMTP_USERNAME` | string | — | Optional. If set, `API_SMTP_PASSWORD` MUST also be set, or boot fails with `ApiConfigError::SmtpAuthIncomplete`. |
| `API_SMTP_PASSWORD` | string | — | Wrapped in `secrecy::SecretString` immediately on parse; `Debug` redacts and the buffer zeroizes on drop. Never logged. Never round-tripped through `serde` (`#[serde(skip)]` on the field). |
| `API_SMTP_TLS_MODE` | enum   | port-derived | `none` / `starttls` / `implicit`. If unset: `465` → `implicit`, `587` → `starttls`, anything else → `none`. `none` emits a `tracing::warn!` at startup because plaintext SMTP is dev-only. |

Recognized enum values for `API_SMTP_TLS_MODE` (case-insensitive):

- `starttls` (also `start_tls`, `start-tls`) — STARTTLS upgrade.
- `implicit` (also `smtps`) — TLS from the first byte.
- `none` — plaintext (dev only; warns at startup).

### Example: production gmail-style relay

```bash
API_SMTP_HOST=smtp.example.com
API_SMTP_PORT=587
API_SMTP_USERNAME=noreply@example.com
API_SMTP_PASSWORD=...           # generate; do not commit
API_SMTP_FROM=noreply@example.com
# API_SMTP_TLS_MODE=starttls    # inferred from port 587
```

### Example: implicit-TLS submission

```bash
API_SMTP_HOST=smtp.example.com
API_SMTP_PORT=465
API_SMTP_USERNAME=noreply@example.com
API_SMTP_PASSWORD=...
API_SMTP_FROM=noreply@example.com
# API_SMTP_TLS_MODE=implicit    # inferred from port 465
```

### Example: in-cluster dev relay (plaintext, no auth)

```bash
API_SMTP_HOST=mailhog
API_SMTP_PORT=1025
API_SMTP_FROM=dev@nebula.local
API_SMTP_TLS_MODE=none          # composition root warns at startup
```

### Security

- Password is held in `SecretString` everywhere: env parser → config
  struct → `lettre::Credentials::new` (the only `ExposeSecret` call).
- `EmailError::Transport(String)` and `EmailError::InvalidAddress(_)`
  never contain the SMTP password — lettre's `Error::Display` does
  not embed credentials (verified against `lettre-0.11.22`), and the
  mapping in `apps/server/src/email/smtp.rs` wraps lettre's error
  rather than propagating it raw.
- `SmtpEmailConfig::password` is `#[serde(skip)]`, so a
  `tracing::error!(?config)` line cannot leak the secret through
  `serde_json::to_string` on an `ApiConfig` snapshot.

### Out of scope (today)

- HTML template rendering — `EmailMessage::body` stays a raw token; a
  future PR introduces `templates/`.
- Mailpit/Mailhog in `deploy/docker/` — local dev stays on `EchoSink`
  unless the operator explicitly wires `API_SMTP_HOST`.
- Bounce / retry logic — handled at the auth-backend caller layer via
  idempotency, not here.
- Multipart / attachments — `text/plain` only.
