---
name: nebula-credential
role: Typed credential contract, runtime, and authority-bound management
status: partial
last-reviewed: 2026-09-23
canon-invariants: [L2-12.5, L2-13.2]
related: [nebula-core, nebula-schema, nebula-storage-port, nebula-storage, nebula-resource]
---

# nebula-credential

## Purpose

Nebula credentials are typed lifecycle objects, not JSON blobs handed to action code. A
`Credential` separates:

- `Properties` — typed setup input validated without workflow-expression resolution;
- `State` — zeroizing runtime material that may be persisted only through the encrypted storage
  composition; and
- `Scheme` — the projected authentication capability a consumer receives.

The crate also owns credential resolution, refresh coordination, and the
management service/controller. It links neither SQL drivers nor general provider HTTP clients.
Integration authors consume its curated contracts through `nebula-sdk`; this crate is an
implementation boundary, not a second branded Rust product.

## Architecture

```text
authenticated API intent
        |
        v
CredentialController -- exactly one --> CredentialTenantAuthority
        |                                  allow / deny
        v
private one-use authorized command
        |
        v
CredentialService --> dyn CredentialPersistence --> storage decorators/backend
                         (nebula-storage-port)        (nebula-storage)
```

The controller accepts public intent but never accepts an owner key, selector, or proof from the
caller. After one authority decision it derives a mandatory `TenantScope`, privately creates a
non-cloneable/non-serializable authorized command, and consumes it in the same call. Absence of an
actor is never administrator authority; system provenance is denied until backed by a verified
durable record.

`CredentialPersistence`, `CredentialOwner`, typed `CredentialSelector`, structural
`StoredCredential`, lifecycle commands, and closed persistence errors are port-local types in
`nebula-storage-port`. This crate depends downward on that object-safe contract.
SQLite/PostgreSQL and the internal in-memory reference adapter, encryption/audit/cache decorators,
schema admission, and key providers live only in `nebula-storage`.

Every read, create, version-fenced replace/tombstone, existence check, cache key, and list is
owner-bound. Generic overwrite and ordinary hard delete do not exist. Metadata may carry a
compatibility/audit owner stamp, but storage never reads it as authority; the owner-qualified
selector and physical owner column are authoritative. Wrong-owner and missing rows are
intentionally indistinguishable.

### Code organization

Canonical Rust imports remain the flat crate-root re-exports. Private module paths
describe ownership, not separate supported APIs:

| Location | Responsibility |
|---|---|
| `contract/`, `scheme/`, `credentials/` | Authoring contracts, projected auth types, and built-in implementations |
| `oauth2/` | The OAuth2 protocol: composition of requests, reading of answers, stored state. A login and a renewal both go through it |
| `scope.rs` | Shared tenant identity and interactive authentication binding; neither grants authority |
| `runtime/projection/` | Slot contract, guarded projection, reports of a refused credential, and worker runtime construction |
| `runtime/refresh/` | Refresh coordination: single flight, the durable claim, reclaim and scheduling |
| `runtime/lifecycle.rs` | Process-lifetime owner for the service, backend-clock refresh scheduling, and reclaim maintenance |
| `service/` | Management commands, authorization, semantic mutations, catalog dispatch, and service adapters |
| `secrets/`, `state_envelope.rs` | Secret handling and persisted-state encoding |

Management and worker consumers share one head-check/load/project implementation.
`service/slot.rs` adapts that boundary to the service API and owns binding validation;
it does not own a second projection implementation. Worker construction does not
acquire a management service or refresh collaborators.

## Main public contracts

### Type system

- `Credential` with `Properties`, `State`, and `Scheme` associated types.
- `CredentialState`, `AuthScheme`, and the sensitive/public/external scheme classifications.
- Capability sub-traits: `Interactive`, `Refreshable`, `Revocable`, and `Testable`.
- `CredentialRegistry`: the one table of credential types a process runs. An entry is the admitted
  definition together with the operations of the type, so a listed type can always be acquired,
  read, refreshed, tested and revoked as it declares. `nebula-plugin` fills it from the frozen
  plugin set; `register` refuses invalid metadata, a duplicate key and a refresh the scheme
  cannot have.
- Built-in typed schemes and credentials used by first-party compositions.

Capabilities originate in trait membership. Registry bitflags are a derived discovery projection,
not a caller-supplied assertion.

A credential is a `nebula_component::Component` of kind `kind::Credential`. Its
`Component::metadata()` returns the key-free, schema-free shared
`nebula_metadata::Metadata`: `new(MetadataName, description)` or
`try_new(name, description)`. The credential's identity is `Component::KEY`, declared once;
the registry stamps it at admission, so a catalog entry cannot name another credential.
There is no auth-pattern argument or getter either:
admission derives the pattern from `<C::Scheme as AuthScheme>::pattern()`.
The metadata uses the shared catalog vocabulary: `Icon` for inline, URL-backed, or absent icons;
`with_icon`, `with_inline_icon`, and `with_url_icon` as the only icon setters;
`mark_experimental`, `mark_beta`, `mark_stable`, and `with_deprecation` for lifecycle; and
`with_tags`/`add_tag`, typed `with_categories`, and `add_link` for discovery.
`with_documentation_url` authors the Overview link. Tags are trimmed, sorted, and
deduplicated; categories and links also have canonical ordering.
`schema_of::<C::Config>()` is fallible, returning a checked schema or a lint report;
registry admission is the only path that combines it with the metadata into immutable
`CredentialDefinition` before installing dispatch. Persisted metadata is
`RecordedCredentialDefinition` evidence and must be re-admitted against the fresh definition.
Catalog wire v2 uses nested `base` with required `metadata_wire_version: 2` and
rejects legacy flat/unversioned records. Recorded serde errors discard submitted
keys, values, and raw causes; admission errors never retain a schema report.
Use bounded `from_slice`/`from_reader` for raw record ingress: generic serde is
structural validation only, not a parser-allocation guarantee. See
[catalog migration and limits](../../docs/INTEGRATION_MODEL.md#catalog-construction-and-wire-migration).
An untyped fixture can declare `Properties = serde_json::Value`; `ResolvedValues` is a
runtime proof and must not be used as a properties declaration.

### Runtime

- `RefreshCoordinator` for the one path that contacts a provider to refresh or revoke:
  single-flight in the process, a durable claim across replicas, and a durable retry gate.
- `CredentialGuard` for redacted, zeroizing access to projected material.
- `WithCredential<C>` for an option source of a form that lists the data of an
  account.
- Pending-state, refresh, and revocation contracts.
- `ValidatedCredentialBinding` for slot binding without caller-created tenant authority.
- `CredentialSlotResolver` for object-safe, tenant-scoped action/resource projection. It reads a
  secret-free owner-qualified head first, validates the expected credential key and capabilities,
  then decrypts and projects into an opaque `ErasedCredentialGuard`. The guard carries the
  authoritative material epoch and aggregate revision for stale-refresh rejection; its private
  erased storage is recoverable only through checked typed extraction.
- `CredentialAvailabilityObserver` for a secret-free availability check: exactly one
  owner-qualified operational-head read answers whether the credential may be used now
  (`Available`, `RefreshInFlight`, or `Blocked` by reauthentication, a revoke in flight, or an
  operation awaiting reconciliation) and at which `(material_epoch, revision)`, plus the use
  revision (`admission_epoch`) when the status is `Open`; it never loads,
  decrypts or projects material. `CredentialProjectionRuntime` and `CredentialService` implement
  it and expose it through the defaulted `CredentialSlotResolver::as_availability_observer`
  upcast, and as an owned `Arc` through `into_availability_observer`. Resource rows use it to
  suspend while a credential denies use at the material they hold, and to project only when
  material advanced; a strict resource manager holds the owned observer and reads it before
  every new unit of work. Its `report_refusal` is the way back: a service answered that it does
  not take the material of one epoch, and the owner of the credential says what will come of it
  (`CredentialRefusalOutcome`). See [When a service refuses a
  credential](#when-a-service-refuses-a-credential). The bounded refresh join every consumer shares
  (`REFRESH_JOIN_WAIT`, `REFRESH_JOIN_FIRST_PAUSE`, `REFRESH_JOIN_MAX_PAUSE`,
  `REFRESH_BUSY_RETRY_AFTER`) is public.
- `CredentialProjectionRuntime` for worker-side read/project composition from an already-secured
  persistence stack and a registry. The runtime owns no refresh coordinator, reclaim sweep,
  pending acquisition state, or management authority. The only thing it writes is that a refused
  credential is due for its refresh.

### Management

- `CredentialService` for crate-private semantic CRUD, acquisition, and lifecycle implementation,
  with public technical reads, binding validation, and slot resolution.
- `CredentialController`, `CredentialCommand`, and `CredentialCommandResult` for authenticated
  management calls.
- `CredentialTenantAuthority`, `CredentialActor`, `CredentialOperation`, and
  `AuthorizationDecision` for injected policy.
- `CredentialServiceError` with a non-empty, secret-safe `CredentialValidationReport` carrying only
  RFC 6901 paths and stable codes. An issue of the properties names the refused `field` of the form,
  never a key that the form does not have.

The service does not expose a store handle or any unscoped read. Runtime construction remains a
composition concern rather than an integration-author API.

`CredentialCommand::Reauthorize` starts interactive authorization for an existing
owner-qualified credential. The service derives its immutable type and records the
observed version and material epoch inside encrypted pending state. Universal
continuation reads this durable intent: create flows still create a new credential,
while reauthorization replaces only the original fenced aggregate and preserves its
identity and display metadata. Stale intent is rejected before provider work where
observable and checked again atomically at replacement. Callers never supply aggregate
fences; the continuation's credential key is only a bound dispatch hint.

### What a credential was made from

A type turns the submitted properties into its state, and a login leaves only tokens of them. So the
properties are kept beside the state in the encrypted payload, without the secrets, for the form that
edits the credential.

- `CredentialCommand::GetProperties` reads them (`CredentialProperties`) and needs
  `Permission::CredentialWrite`, like the update they are for. They go through the schema that the type
  has now, so a field that has become a secret is not shown.
- `withheld` names the places of the secrets that were submitted. An update takes the whole properties,
  so each secret has to be submitted again.
- An update and a new login bring new properties. A refresh and a change of the hosts keep those of the
  row.
- `data` is `None` for a credential from before this, for a type whose `Config` describes no fields
  (`serde_json::Value`), and for properties too large to be stored with the state.

### Hosts a credential may be sent to

Whoever may edit a workspace can point a resource at a host of their own and bind any credential of
the workspace to it. The list of hosts of a credential (`AllowedHosts`) takes that away: a resource
that would send the credential elsewhere is refused before it gets the secret.

- An entry is a host (`api.example.com`, `10.0.0.5`, `[::1]`) or `*.` and a domain, for every host
  below that domain and not for the domain itself. A list has 1 to 64 entries. A credential without a
  list may be sent anywhere.
- `CredentialCommand::GetHosts` reads the list. `LimitHosts` needs `Permission::CredentialWrite` and
  can only take hosts away (`CredentialServiceError::HostsWidened` otherwise). `SetHosts` changes or
  drops the list and needs `Permission::CredentialHosts`, which only a workspace administrator has.
  An update, a new login and a refresh keep the list.
- The list travels with the material: `CredentialGuardMetadata::allowed_hosts` hands it to the
  consumer, and a change of the list advances the material epoch, so every process that holds the
  credential reads it again. The expiry, a retry gate and an outstanding login stay as they are.
- `nebula-resource` compares the list with `ResourceConfig::credential_hosts`. A resource that does
  not say where it sends a credential gets none with a list. Neither does a `#[credential]` slot of an
  action or an option source of a form (`WithCredential`), because nothing says where they send it.

The list is about what an integration does with the secret. It does not cover the requests of the
credential type itself, such as the renewal of a token at its token URL or the check after a login.
It is no sandbox either: a plugin is trusted code and could send a secret anywhere.

### Breaking technical API migration

Direct `CredentialService::create`, `update`, `delete`, `test`, `refresh`, `revoke`, `resolve`,
and `continue_resolve` calls from outside this crate no longer compile. Submit the corresponding
`CredentialCommand` through `CredentialController` with the actor and resolved scope, then handle
`CredentialCommandResult`. This also applies to cross-crate test fixtures: inject a test authority
at the controller boundary instead of reopening service methods. `get`, `list`, binding validation,
and slot projection remain public technical reads; their scope inputs do not grant authority.

`CredentialResolver`, its cached `CredentialHandle`s, `SchemeFactory`/`SchemeGuard`, and
`CredentialPolicy` with `fn policy` are gone. They were a second refresh path that no production
code called. Consumers receive material through slot projection, and a refresh is a management
command or the scheduler's work, both through `CredentialService`.

The `compile_fail_service_mutations_private` suite checks the external visibility boundary.
This restriction does not implement an operation ledger, transactional audit/outbox, or a global
sole-semantic-writer guarantee; those remain K3 work.

## Property validation and secrecy

The supported authenticated HTTP mutation path uses one command/validation pipeline:

1. authorize the public management command once in `CredentialController`;
2. decode property JSON with the declared schema's `values_from_wire` into literal
   `AuthoredValue`, using the checked `C::Config` schema captured at registration;
3. consume it through `validate`, folding aliases, applying transforms once, and promoting
   declared secrets before prepared values escape;
4. consume the prepared token with `resolve_data` to obtain schema-bound values, with full rules
   and conditional policies checked and no expression engine involved;
5. decode `C::Config` exactly once using explicit
   `into_typed_exposing_secrets::<C::Config>()` at the trusted typed-input boundary; and
6. pass the typed properties by reference to credential resolve dispatch.

The API schema port is a catalog/form read model, not a second mutation validator. Its absence does
not block an otherwise wired credential command path.

The pipeline deliberately never calls `ValidValues::resolve` against a workflow expression
context. `resolve_data` rejects executable expression nodes; template-looking strings and
`$expr`-shaped objects supplied as ordinary JSON remain data and still undergo the declared
type checks. Secrets cannot depend on per-execution variables.

Providers receive typed properties whose declared secret fields are zeroizing `SecretString`,
not raw JSON scalars. Ordinary `into_typed` refuses any secret-bearing tree rather than turning
redaction markers into credentials. Explicit typed exposure transfers plaintext to the target,
which is responsible for
its protection and zeroization. Parser/decoder source chains remain redacted. Required-field and
type failures must be rejected before provider dispatch, not bypassed by constructing an unbound
or gradual-`Any` proof for a credential with a concrete properties schema.

Only structural path/code pairs cross the validation and public HTTP management boundaries.
Validator messages, parameters, submitted values, provider text, and source errors are discarded
by the controller/gateway mapping because custom validators or providers may echo secret material.
Internal technical `CredentialServiceError` values may still carry diagnostic strings; they are not
an SDK/HTTP error contract and must never be rendered into public responses or secret-bearing logs.

## Plane law

This crate models Plane-B integration credentials. Plane-A user login OAuth belongs to
`nebula-api` authentication. The public Plane-B HTTP surface is the universal credential command
and `resolve` / `resolve/continue` model; provider-specific browser ceremony routes remain parked.
`OAuth2Credential` runs on it: the `core` plugin contributes the type, and `apps/server` injects the
hardened transport.

## Connecting an OAuth2 provider

A service that Nebula knows by name has a credential type of its own, whose form asks for no
address: GitHub, Google, Microsoft and Slack in
[`nebula-plugin-services`](../plugin-services/README.md). Such a type is a form and an
`OAuth2Service`; login and renewal are the ones of `src/oauth2/`, which `oauth2` uses too. The
service sends the browser back to the callback address of the deployment
(`CredentialService::with_callback_url`).

A credential remembers whose account it is: `CredentialHead::account`, the `account` of a
credential in the HTTP API. It is there for people, who tell two credentials of one service apart
by it, and nothing is decided by it. It comes from the login:

- An answer with an ID token has it, which the scope `openid` asks for. The claims
  `preferred_username`, `email` and `name` are read, in this order.
- Otherwise a type that implements `Testable` is asked once the login is complete. The question
  gets five seconds, and no answer to it fails the login. GitHub and Slack are asked this way, with
  an `OAuth2Whoami`, which serves the check of a stored credential as well.

Renames and renewals keep the name. New material brings its own or none.

For every other provider there is `oauth2`. Its form takes the addresses, which stand in the
documentation of the provider. For Atlassian, for example, they are
`https://auth.atlassian.com/authorize?audience=api.atlassian.com&prompt=consent` and
`https://auth.atlassian.com/oauth/token`. No test in this repository talks to a live provider.

- A parameter that only one provider knows goes into `auth_url`, like the two of Atlassian. The
  parameters of the protocol itself cannot be set there.
- Without a refresh token the credential ends with its access token. Many providers issue one only
  for a scope such as `offline_access`.
- Scopes are joined with a space. A provider that wants commas gets them from one entry that has
  commas in it.
- PKCE is always sent. A provider that refuses it needs a type of its own.

What a token endpoint answers is read in one of three ways:

| Answer | A login | A renewal |
|---|---|---|
| Tokens. Scopes may be separated by spaces or commas or be a list, and may differ from the requested ones; `token_type` may be missing | stored | stored |
| A refusal: any 4xx, or a known error code with status 2xx | fails with a code that names what to change, such as `oauth.redirect_uri_mismatch` | `invalid_grant` needs a new login. After 408, 425, 429, `temporarily_unavailable`, `server_error` or a 4xx without a reason it is tried again a minute later; any other reason stops the renewals until the credential is changed |
| Anything else, such as a 5xx or no answer | fails; a success that cannot be read is an unknown outcome | the outcome is unknown. The same request is sent again after 1 minute, then 2, 4, 8 and every 15 minutes. If the lost answer had replaced the refresh token, the provider refuses the repeat and a new login is needed |

## Invariants

- In the first-party secure composition, stored secret state is zeroized in process and encrypted at
  rest; no supported API/SDK debug bypass exists.
- Consumers receive projected schemes, not stored state or persistence rows.
- Supported authenticated HTTP management reaches persistence only after one authority decision for
  the exact command. External service management callers must use the controller; lower-level
  runtime and persistence contracts still prevent treating this as global K3 closure.
- Owner identity is mandatory and selector-bound; there is no optional/global owner shortcut.
- Revocation and management deletion are the same terminal, version-fenced tombstone transition;
  a tombstone cannot carry secret bytes or other live-only fields and its id cannot be resurrected.
- Ready SQLite/PostgreSQL stores pass fail-closed schema admission and canonical migration before
  they can be constructed; unchecked raw pools are not a composition surface.
- Each refresh implementation receives one move-only `RefreshAttempt`. Provider dispatch consumes
  that witness; transport failure or an ambiguous/malformed response can produce only an
  outcome-unknown report. The durable claim is released only over a stored result: new material, a
  reauthentication decision, or a retry gate, which for an unknown outcome is a growing pause
  (`RefreshUnconfirmed`). Coalescing and persistence outcomes remain framework-owned.
- Refresh authority is compared through the durable material epoch, never serialized-byte
  equality or the general row version. Display-only writes preserve the epoch and are merged before
  provider dispatch and again into the post-provider write-back, so a rename during the provider
  call never costs rotated material; explicit material/reconnect, durable reauthentication decisions, and
  successful refresh transitions advance it even when bytes are identical, and clear any retry
  gate.
- A known refresh outcome whose required retry-gate or reauthentication transition definitely
  failed is `RefreshFinalization`, distinct from an ambiguous `OutcomeUnknown`. Both retain the
  claim and are non-retryable. Payload-free L1 completion preserves that distinction for concurrent
  waiters: retry-unsafe completion becomes `RefreshReconciliationRequired`, while only an unknown
  completion becomes `OutcomeUnknown`.
- Credential properties never resolve workflow expressions.
- Durable business state never relies on `nebula-eventbus`; events are observations/wake hints.
- Due-refresh cycles, candidate dispositions, reclaim failures, and released normal claims emit
  pre-bound metrics with closed outcome labels; credential and tenant identities never become
  metric labels.
- Provider-controlled strings never become public validation or HTTP error text.
- No raw writer, admin repository, runtime constructor, or unscoped resolver is exposed through the
  supported API/SDK. `CredentialPersistence` and construction seams remain unsupported technical
  contracts for trusted workspace composition.

## Features and checks

- `rotation` gates evolving rotation support.
- `cargo nextest run -p nebula-credential`
- `cargo test -p nebula-credential --doc`
- Compile-fail suites under `tests/compile_fail_*` lock down capability, sensitivity, guard, slot,
  and service-management visibility invariants.

## Durable operation incidents

Refresh and revoke share one credential-scoped exclusion claim, but retain different durable
operation kinds. A revoke claim pins the material epoch it will invalidate before provider
dispatch. New projections, health tests, and material replacement refuse an outstanding
operation; an already acquired guard keeps its original material. This projection gate does
not by itself invalidate clients already cached inside a resource pool.

Reconciliation is operation-specific. A refresh decision cannot clear a revoke incident.
`ProviderRevoked` atomically tombstones the epoch-qualified credential, records the decision
and evidence digest, and clears the claim. `ProviderNotRevoked` records the decision and
reopens the unchanged credential. A display-only edit does not change the material epoch;
both normal revoke completion and recovery atomically tombstone the current row under the
pinned epoch. A rename cannot turn confirmed provider success into a version-CAS failure.
An authority-changing replacement cannot pass an
outstanding revoke claim. Every decision names the incident it resolves. Repeating the same
incident, decision and evidence is safe after a lost acknowledgement, including after tombstoning;
if a newer incident poisoned the credential meanwhile, the repeat is answered from the old
incident's record and never resolves the new one.

Local coalescing groups refresh and revoke separately; the shared durable claim still
serializes their provider calls. If refresh replaces material while revoke is waiting,
the stale revoke returns a version conflict before provider dispatch.

Management lifecycle reports `operation_in_flight` or `reconciliation_required` with a public
operation category and, for `reconciliation_required`, the incident a decision must name. It
exposes no live claim id, generation, holder, or fencing token. Operational
heads are read from one backend snapshot, including list results. Secret projection uses a
fresh aggregate/operation snapshot even when the stored credential is static or unexpired.

Pre-upgrade claims did not record whether the provider call was refresh or revoke. Migration
preserves those records as unclassified; it never guesses their operation or permits a refresh
decision to reopen them. Stop old writers before the operation-aware schema upgrade. A legacy
unclassified incident requires explicit credential deletion and fresh acquisition; deletion
keeps the original credential id terminal and does not claim to undo a provider effect.

This protocol identifies refresh/revoke incidents. It is not the general command receipt
ledger: reserving acquisition identity before provider dispatch and recovering lost create or
material-update acknowledgements remain separate work.

## Known limits

- First-party OAuth acquisition uses the universal authenticated resolve/continue flow;
  reauthorization preserves the existing credential identity through a durable fenced intent.
- Proactive pre-expiry refresh and some rotation behavior remain evolving.
- A refused credential is reported by the calls of a managed resource. An action that holds the
  credential itself, in a `#[credential]` slot of its own, has no way to report it yet.
- An action has no way to say where it sends the credential of its own slot, so such a slot refuses a
  credential that has a list of hosts. The action can use the credential through a resource. A form
  source has no way either, so a list of an account's data stays empty for a limited credential.
- A credential whose stored payload cannot be read has no list anybody could change. It has to be
  deleted and created again.
- Material always comes from the encrypted local store. Reading it from an external secret
  manager (Vault and the like) and issuing short-lived leased secrets are not supported.
- Production management composition (key policy, catalog, refresh transport, and
  authority) lives in `apps/server`; workers may compose only the projection runtime over the
  same secured persistence backend. API fixtures inject a deterministic no-network refresh adapter; they do
  not carry a second HTTP implementation. The first-party refresh transport enforces
  rustls/HTTPS-only, no redirects/retries/implicit proxies, and connect-time all-answer
  global-unicast DNS validation. A downstream implementation of the technical `RefreshTransport`
  seam must enforce the same connect policy; only the first-party adapter is mechanically covered
  by this workspace's DNS/redirect/proxy behavior tests. The first-party server binds claims to
  the selected admitted SQLite/PostgreSQL credential pool, uses a process-unique replica ID, and retains the sole
  periodic poison-accounting sweep for its complete serving lifecycle.
- A lost database acknowledgement after commit is `OutcomeUnknown`. K2 never replays it
  automatically. The same holds for a process that stops while a provider is being asked: nothing
  stored tells how far the call came. An expired provider-side-effect claim remains durable fail-closed poison, and
  elapsed TTL never grants replay authority. Owner-qualified reconciliation ships as the credential
  reconcile command, and the operator decision it records is what authorizes the credential's use
  again; safe operation replay/idempotency belongs to K3.
- Interim audit is non-authoritative observation. It cannot make a confirmed mutation fail;
  atomic audit/outbox evidence belongs to K3.
- Tombstoning clears current live material but does not claim historical erasure from database
  WAL, snapshots, or backups; retention/key-destruction policy is a separate operator concern.
- Service management methods are crate-private, closing direct external calls at that boundary.
  K3 still requires semantic idempotency/operation-ledger enforcement and a global sole management
  writer; technical runtime and persistence seams remain available to trusted composition.
- The first-party server supplies the apps-owned workspace-directory and membership composition
  over its selected memory, SQLite, or PostgreSQL tenant-directory backend. It creates no implicit
  tenant or owner. SQLite and PostgreSQL require operator bootstrap of durable authority before
  credential commands can be authorized; memory remains a process-local development/test profile.
  K4 still owes the supported SDK client and embedded deployment facades.

## Related

- Root `AGENTS.md` for layer and supported-surface invariants.
- `docs/PRODUCT_CANON.md` §12.5 and §13.2.
- `docs/INTEGRATION_MODEL.md` for the Credential/Resource/Action connection model.
- `crates/storage-port/README.md` and `crates/storage/README.md` for persistence contracts and
  adapters.
