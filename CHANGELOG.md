# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html)
once a stable release ships. While the workspace is `frontier`, breaking
changes are expected between minor releases — call them out here.

## [Unreleased]

### Breaking

- **A wait for an approval is a question to people.** `WaitCondition::Approval` had
  no way to say no, and nothing in the product could answer it. A node now asks a
  `Question` with choices, and only the answer of a person or the deadline ends the
  wait. Migration 20 removes the wake-ups and tokens of the old kind. No action of
  this repository waited so. If an action of your own did, cancel its waiting
  executions before the update: this version can neither go on with them nor cancel
  them, and it cannot show their details, cancelled or not. How a question looks to
  an author and to a client is under Added.

  | Before | After |
  |---|---|
  | `WaitCondition::Approval { approver, message }` | `WaitCondition::Question(Box<Question>)` |
  | `WaitSignal::Approval`, `ResumeTarget::Approval` | `WaitSignal::Question { id }`, `ResumeTarget::Question { question_id }` |
  | `ResumeTokenWaitKind::Approval`, a bearer token for an approval | none: a question is answered by its id, by somebody who is signed in |
  | `resume_target: None` wakes every wait for a signal | every one but a question |
  | `ExecutionCommandService::signal(scope, id, principal, signal, w3c)` of the engine | without `principal`; `Signal::Approval` and `ExecutionCommandError::ApproverNotUser` are gone, and `QuestionService::answer` takes an answer |
  | `ExecutionNodeWaitKind::Approval` of `nebula-api-contract` | `Question`, and `ExecutionNodeWait` has one more field, `question_id` |
  | `ExecutionStores { .. }` of the engine | has one more field, `questions`; each backend of `nebula-storage` has the store |
  | `TransitionBatch` | `with_questions`; an own `ExecutionStore` writes them with the commit and closes the open ones of a finished execution |
  | `Permission` | one more, `ExecutionAnswer`, the token scope `executions:answer` |

- **A run that waits is `paused`.** That was so for a run that waits for a signal
  without a deadline. It is now the same for a timer, for the next attempt of a
  failed node and for a signal with a deadline, if the run has nothing to do for 5
  seconds or longer. Code that waits for the end of a run by asking whether it is
  still `running` has to take `paused` for "not over" too. Why is under Fixed.

  | Before | After |
  |---|---|
  | `ExecutionEvent::ExecutionFinished` at the end of each turn, also for a paused run | only for a final status; `ExecutionPaused { execution_id, wake_at }` for a pause |
  | `nebula_workflow_executions_started_total` counts a run again after a pause | counts it once; `nebula_workflow_executions_paused_total` counts the pauses |
  | `nebula_workflow_execution_duration_seconds` of the last turn | from the start of the run, with its waits |
  | `ExecutionFinished` of a cancelled run without a turn: no reason, zero time | `ExecutionTerminationReason::Cancelled` and the time since its start |
  | `WorkflowEngine` of your own | nothing changes; `with_wait_release(min_wait)` ends the turns that only wait |
  | `spawn_timer_scanner(interval, shutdown)` | `spawn_timer_scanner(interval, max_turns, shutdown)` |
  | `ExecutionNode { .. }` of `nebula-api-contract` | has one more field, `wait` |

- **The operation ledger keeps the request of an unanswered write.** Code that
  embeds the engine or implements a storage port changes as below. Users of the SDK and
  of the HTTP API change nothing. Migration 0019 adds four columns to `operation_ledger`.
  Stop the workers of an older build before it runs: an older build does not erase a
  kept request, so the database refuses its answer to an effect that a new build
  prepared. What the ledger keeps is under Added.

  | Before | After |
  |---|---|
  | `ExecutionStores { .., operation_ledger }` | also `request_vault: Arc<dyn RequestVault>`: `KeyringRequestVault::from(&keyring)`, or `KeyringRequestVault::ephemeral()` for stores in memory |
  | `EffectSlotBinding { .., observation }` | also `effect: Option<&DescribedEffect>`; `None` describes nothing |
  | `OperationLedger` | an implementation adds `read_effect` |
  | `CredentialKeyring::identity_legacy()` | `legacy()` |

- **A node says for which version of its action it was filled in.** An activation
  now adds `form_version` to the nodes of the workflow that it publishes. Code that
  compares the nodes it has sent with the ones it reads back has to ignore that
  field. The desktop client of version 0.46 does not: it reports a conflict after
  a publication that went through, so update it together with the server. An
  editor that saves nodes sends `form_version` back as it has read it, or gives
  `expected_revision`: then the server keeps a version that was left out. Other
  code needs no change. The Rust types below have a new field,
  and code that builds them adds it. What the fields are for is under Added.

  | Before | After |
  |---|---|
  | `WorkflowDocumentResponse { .., revision }` | also `outdated_nodes: Vec<OutdatedWorkflowNode>`; empty if there is none, or if the server cannot tell |
  | `ComponentFormResponse { form, topology_form }` | also `version: Option<String>`; `Some` for an action |

- **A workflow with an empty slot is not activated.** A node could leave a slot
  without the resource or the credential it needs, or name a deleted one. Such a
  workflow passed `/validate` and was activated, and only its start failed, with a
  text that named no slot. Now all three answer with the node, the slot and the
  reason, for every slot at once
  ([contract](crates/schema/docs/FORM_SCHEMA.md#showing-the-servers-errors)).

  | Before | After |
  |---|---|
  | `POST .../workflows/{wf}/validate` says `valid: true` | `valid: false`, with an entry such as `/nodes/send/slot_bindings/account`, rule `required` |
  | `POST .../workflows/{wf}/activate` answers `200` | `422` with the same entries; choose a resource or a credential in the slot first |
  | A start answers `422` without `errors` | the same `422` with `errors` |
  | `nebula_engine::BindingResolutionError::{NotFound, Ambiguous, Incompatible}` | `Unfilled(UnfilledSlots)`: every slot with its `SlotFault` |
  | `WorkflowActivationService::validate_definition(&definition)` | `validate_definition(&scope, &definition).await`, which returns a `WorkflowActivationError` |
  | `WorkflowActivationError::Compilation(error)` | `Refused(faults)`; `faults.compilation()` is the error of the compiler |

- **A save does not turn a workflow off any more.** `PUT .../workflows/{wf}` of an
  activated workflow saves a draft beside the activated version, which starts go
  on using. Whoever saved a workflow to stop it calls
  `POST .../workflows/{wf}/deactivate`. What the draft is for is under Added.

  | Before | After |
  |---|---|
  | `WorkflowResponse { .., state, errors }` | also `has_draft: bool`; absent from the JSON if there is no draft |
  | `WorkflowStore::save_with_published_version` | `save_with_version`; a version without `published` is a draft |
  | `WorkflowVersionStore` | an implementation adds `get_latest`, the version with the highest number |

- **A workflow says whether it fits the build.** The Rust type
  `nebula_api_contract::v1::workflow::WorkflowResponse` has two new fields. Code
  that builds it adds them; code that reads the JSON needs no change. What they
  mean is under Added.

  | Before | After |
  |---|---|
  | `WorkflowResponse { .., created_at, updated_at }` | also `state: Option<WorkflowState>` and `errors: Vec<ValidationFieldError>`; `None` and an empty list if there is nothing to say |

- **An execution says what keeps it from going on.** The Rust type
  `nebula_api_contract::v1::execution::ExecutionDetailResponse` has a new field.
  Code that builds it adds it; code that reads the JSON needs no change. What it
  means is under Added.

  | Before | After |
  |---|---|
  | `ExecutionDetailResponse { .., total_output_bytes }` | also `blocked_by: Vec<ValidationFieldError>`; an empty list if nothing is in the way |
  | `TurnRecovery` | an implementation adds `list_left_behind` |
  | `WorkerRuntimeBuilder` | `with_execution_carry_over(service, patience)`; without it executions of other builds stay where they are |

- **Checking a workflow names the field and the rule.** `POST
  .../workflows/{wf}/validate` returned texts such as `CODE at /nodes/a/…`. Its
  `errors` are now the entries that a refused activation has, so a form shows
  them in one way ([contract](crates/schema/docs/FORM_SCHEMA.md#showing-the-servers-errors)).

  | Before | After |
  |---|---|
  | `WorkflowValidateResponse::errors: Vec<String>` | `Vec<ValidationFieldError>` |
  | `ValidationFieldError { code, detail, .. }` | also `rule`: `None`, or the rule of the form that the value broke |

- **A credential has one refresh path.** `nebula-credential` carried a second
  one that no production code called: `CredentialResolver` with its cached
  handles, scheme factory, circuit breaker and policy routing. It is gone, and
  so is what only it used.

  | Before | After |
  |---|---|
  | `CredentialResolver::resolve*`, `CredentialHandle` | slot projection: `CredentialSlotResolver` in the runtime, a `#[credential]` slot in an integration |
  | `CredentialResolver::resolve_with_refresh` | the `Refresh` command of `CredentialController`, or the scheduler |
  | `fn policy` in `#[credential]`, `CredentialPolicy`, `CredentialLifecycle`, `RefreshStrategy`, `RevokeStrategy` | delete; `Refreshable` and `Revocable` decide what a credential can do |
  | `SchemeGuard`, `SchemeFactory`, `RedactedSecret`, `NoCredential`, `ResolutionStage`, `nebula_credential::prelude` | delete; use `CredentialGuard` and the crate root |
  | `CredentialService::from_secure_parts(store, resolver, ..)` | pass the `RefreshCoordinator` and the `RefreshTransport` in its place |
  | metrics `nebula_credential_refresh_coord_circuit_total` and `nebula_credential_resolver_reauth_persist_cas_exhausted_total` | none; only the removed path counted them |

- **A credential type is registered once, by the plugin that contributes it.**
  It used to need three registrations that nothing connected: the plugin, a
  `CredentialRegistry` and a `DispatchOps` table, the last two repeated by hand
  in the server and in the worker. A type a third-party plugin contributed was
  accepted in a workflow and could not run. `PluginRegistry::freeze` now fills
  one `CredentialRegistry` with the definition and the operations of every
  contributed type, and refuses a type that cannot run
  (`PLUGIN_FREEZE:CREDENTIAL_ADMISSION`).

  | Before | After |
  |---|---|
  | `DispatchOps`, `register_runtime_ops`, `register_interactive_ops`, `register_refreshable_ops`, `register_revocable_ops`, `register_testable_ops`, `DispatchError` | delete; the type brings its operations |
  | `registry.register(MyCredential, "my-crate")` | `registry.register(&MyCredential)`, or contribute it from a plugin and take `FrozenPluginRegistry::credential_registry` |
  | `register_builtins(&mut registry)` | the `core` plugin contributes the built-in types |
  | `CredentialService::from_secure_parts(.., registry, ops, ..)`, `CredentialProjectionRuntime::from_secure_parts(store, registry, ops, source)` | the same without `ops` |
  | `registry.is_refreshable(key)` and the like, `CredentialRegistry::resolve*` | `registry.capabilities_of(key)`, `registry.definition(key)` |
  | `contract::plugin_capability_report::Is*` written by hand | write the type with `#[credential]` |
  | `CredentialServiceError::CapabilityWithoutOps` | none; it cannot happen |

  `Credential::State` must now implement `StateWireFingerprint` and
  `Credential::Scheme` must implement `Zeroize`; both were required before by
  the registration of the operations, so a type that could run has them. A
  stored credential whose type is not registered answers `TypeUnknown` to
  refresh, test and revoke, where it answered `CapabilityUnsupported`.

- **Leased credentials and external secret providers are removed.** Neither could
  run: every operation refused an external source as not wired, and nothing ever
  registered a lease. Credential material comes from the encrypted local store.

  | Before | After |
  |---|---|
  | `Dynamic`, `fn release` and `LEASE_TTL` in `#[credential]`, `Capabilities::DYNAMIC`, `TypeCapabilities::dynamic`, `CredentialCapability::Dynamic` | delete |
  | `LeaseLifecycle` and its config, `LeaseEvent`, `CredentialObserver::lease_bus` | delete; a revoke is announced once, as `CredentialEvent::Revoked` |
  | `ExternalProvider`, `ExternalProviderChain`, `LeasedProvider`, `StateSource`, `ProviderCacheLayer` | delete |
  | `CredentialServiceError::ExternalSourceNotWired`, `CredentialSlotResolveError::SourceUnavailable`, `CredentialObserveError::SourceUnavailable` | none; they cannot happen |
  | `CredentialProjectionRuntime::from_secure_parts(store, registry, source)?` | `CredentialProjectionRuntime::from_secure_parts(store, registry)` |
  | `CredentialService::from_secure_parts(.., lease, .., source)` | the same without `lease` and `source` |
  | `CredentialLifecycleRuntime::compose_with_refresh_schedule(schedule, config, sweep, lease_config, lease_bus, metrics, build_service)` | `CredentialLifecycleRuntime::compose(service, schedule, config, sweep)`; the variant without a scheduler had no caller |
  | `WorkflowEngine::spawn_resource_rotation_fanout(credential_bus, lease_bus)`, `ResourceFanoutDriver::try_spawn(.., lease_bus, ..)` | the same without `lease_bus` |
  | `RefreshStrategyKind::Lease`, `RefreshStrategyKind::Watched` | delete; no scheme family could declare them |
  | metrics `nebula.credential.dynamic_lease_*` | none; nothing counted them |

- **An action can hold a credential.** A `#[credential]` slot of an action never
  compiled with a real credential type: the derive read the material as the type.
  The slot is now `CredentialHandle<C>`, which names the credential type and holds
  its material. A slot that cannot be filled fails the node with its reason, which
  the node's record now shows ("credential slot `token`: the credential is
  revoked"): every failure used to say "fatal action failure" and none was retried,
  not even a refresh in flight, and an optional slot turned each of them into `None`. A
  workflow that names a deleted credential or resource for an optional slot no
  longer starts; the slot used to be left empty.

  | Before | After |
  |---|---|
  | `#[credential] token: CredentialGuard<..>`, `Option<..>` and `Lazy<..>` of it | `CredentialHandle<C>`, `Option<CredentialHandle<C>>` |
  | `ActionContextExt::resolve_credential_by_id::<C>(id)` | `credential_by_slot::<C>(slot)`, `try_credential_by_slot::<C>(slot)` |
  | `CredentialContextExt` (`credential_by_id`, `has_credential_id`) | a slot, or `ctx.credentials()` |
  | `TestContextBuilder::with_credential(scheme)`, `with_credential_snapshot(key, snapshot)` | `with_credential::<C>(slot, scheme)` |
  | `CredentialSnapshot`, `SnapshotError`, `CredentialRecord`, `CredentialAccessError`, `SchemeMismatch` | delete; only the test context used them |
  | `CredentialRef`, `#[action_phantom]`, `#[capability]`, `nebula_core::Lazy` | delete; nothing could resolve them |
  | `CoreError::CredentialNotFound` for every failed slot | that, or `CoreError::CredentialUnavailable` with a reason and whether to retry |
  | `EngineCredentialAccessor::new(allowed_keys, resolve_fn, action_id)` | built by the engine from the binding manifest |

- **OAuth2 is one protocol.** A login and a renewal read the provider's answer
  with two parsers that disagreed. Both now go through one, which is why the types
  that only described a request are gone. Stored credentials stay readable. A
  login that is waiting for the browser during the upgrade has to be started again.

  | Before | After |
  |---|---|
  | `OAuth2Config`, `AuthCodeBuilder`, `ClientCredentialsBuilder`, `GrantType`, `PkceMethod` | delete; fill `OAuth2Properties` |
  | `OAuth2Pending::config` | `OAuth2Pending::token_url` and `scopes`; `pkce_verifier` is an `Option` |
  | `credentials::OAuth2State`, `credentials::OAuth2Pending` | `nebula_credential::OAuth2State`, `nebula_credential::OAuth2Pending` |
  | `OAuth2State::bearer_header`, `OAuth2State::is_expired` | `OAuth2Token::bearer_header`, `OAuth2Token::is_expired` |

  A `RefreshTransport` or `AcquisitionTransport` of your own must send
  `Accept: application/json`.

- **A login and a check can name the account.** Both results have a place for the
  name, which is `None` for a provider that does not tell.

  | Before | After |
  |---|---|
  | `ResolveResult::Complete(state)`, `ResolveResponse::Complete(state)` | `Complete { state, account }` |
  | `TestResult::Success`, `CredentialGatewayTestResult::Success` | `Success { account }` |
  | `TokenPostResponse`, `TokenPostResponseError` | `OAuthResponse`, `OAuthResponseError` |
  | an `AcquisitionTransport` of your own | add `ask_account`, which sends the question with the token |
  | `CredentialResponse`, `CredentialSummary` and `TestCredentialResponse::Success` built or matched field by field | add `account`; on the wire it is one more optional field |

- **`Provider::on_credential_refresh` says what it did with the instance.** It
  returns `Result<CredentialRefresh, Error>` instead of `Result<(), Error>`:
  `Applied` when the instance works with the new credential, `Replace` when it
  still uses the old one. The default is now `Replace`: before, an instance that
  ignored the refresh went on with the old secret until the provider refused it.

  | Before | After |
  |---|---|
  | `Ok(())` after a login swap in place | `Ok(CredentialRefresh::Applied)` |
  | no override, every call reads the slot | override with `Ok(CredentialRefresh::Applied)`, or each refresh rebuilds the instance |
  | no override, the instance logs in once | nothing to change |

- **`RecoveryGate` never gives up, and every resource has one.** See "A resource
  stops calling a service that does not answer" below. It used to be opt-in,
  stored resources had none, and it heard only of failed connections, never of
  failed calls. After five failed attempts it closed for good, until somebody
  reset it by hand.

  | Before | After |
  |---|---|
  | `RecoveryGateConfig { max_attempts, base_backoff }` | `RecoveryGateConfig { failures, base_backoff, max_backoff }`; `failures` in a row close the gate |
  | `GateState::PermanentlyFailed`, `TryBeginError::PermanentlyFailed`, `RecoveryTicket::fail_permanent` | delete; `fail_transient` |
  | `TryBeginError::AlreadyInProgress(RecoveryWaiter)`, `RecoveryWaiter` | `TryBeginError::AlreadyInProgress { attempt }` |
  | `RecoveryGate::base_backoff`, `RecoveryGate::backoff_for_attempt` | `RecoveryGate::config` |
  | `recovery_gate: None` for a row without a gate | `ResiliencePolicy::without_recovery_gate()` in `Provider::resilience` |
  | `Exhausted` from `create` closed the gate | an answer: it does not |

- **`ResidentProvider::stale_after` is removed.** Nothing ever read it, so a
  resident instance was never replaced by age. Delete the override; report a
  dead instance from `is_alive_sync` and set `recreate_on_failure`.
- **`Manager::reload_config` and `Manager::get_row` take the row at exactly the
  scope they are given.** They used to fall back to the global row, so a reload
  addressed to one workspace could change the row everyone uses. For a scope
  without a row of its own, `reload_config` now returns `NotFound` and `get_row`
  returns `None`.

- **The `computed` form field is removed.** Nothing evaluated it and nothing used
  it. `Property::computed`, `ComputedField`, `ComputedReturn` and
  `FormInput::Computed` are gone, also from `nebula_sdk`. A field that must hold
  an expression says so with `.expression_mode(ExpressionMode::Required)`, and
  its value is checked.

- **A form condition that can never hold no longer builds.** A `visible_when`,
  `required_when` or a rule that compares a select, a number or a switch with a
  value it never has reports `rule.impossible_value`, and two options of a select
  with one value report `option.duplicate`. Both built before, and the field
  never appeared. Correct the value in the condition.

- **One schema model.** The definition graph is removed from `nebula-schema`:
  `#[schema_type(..)]`, the `PropertyType` derive, `InputContract`,
  `OutputContract` and what belongs to them. Nothing in the engine used it. Write
  `#[derive(Schema, Deserialize)]` in place of `#[schema_type(input)]`. A type that
  contains itself no longer derives a schema; use `serde_json::Value` for the
  nested part ([details](crates/schema/CHANGELOG.md)).

- **A form field has one attribute, `#[property(..)]`.** `#[derive(Schema)]` and
  `#[derive(EnumSelect)]` no longer read `#[field(..)]`, and `#[validate(..)]`
  belongs to the `Validator` derive alone. A declaration that still has one of
  them does not compile, unless the type also derives `Validator`: then
  `#[validate(..)]` compiles and the form does not have that rule.

  | Before | After |
  |---|---|
  | `field(label, description, placeholder, hint, group)` | `property(display(..))` |
  | `field(multiline)` | `property(display(widget = textarea))` |
  | `field(secret)`, `field(default = 5)` | `property(input(secret))`, `property(input(default = 5))` |
  | `field(no_expression)`, `field(expression_required)` | `property(input(expressions = forbidden))`, `property(input(expressions = required))` |
  | `validate(required)` | nothing, or `property(input(required))` on `Option<T>` |
  | `validate(url, length(..), ..)` | `property(validate(url, length(..), ..))` |
  | `field(enum_select)` | nothing: a type that derives `EnumSelect` is a select |
  | `field(skip)` | `#[serde(skip)]` |
  | `field(emit_as = "..")` | a field built by hand with `.emit_as("..")` |

  A `Vec` of an enum that derives `EnumSelect` is now a select with several
  answers. An option has the value that serde writes: an enum without
  `rename_all` had `simple_variant` in the form and `SimpleVariant` in serde, so
  the chosen value could not be read. Add `#[serde(rename_all = "snake_case")]`
  to keep the old values ([details](crates/schema/CHANGELOG.md)).

- **The parameters of a node are data plus sources.** A parameter used to be a
  tagged value (`ParamValue`), so an expression or a reference could only fill a
  whole parameter. Now `NodeParameters` holds plain `data` and a list of
  `sources`, each with the address of the value it computes, at any depth:

  ```json
  {
    "data": {"to": "ops@example.com", "order": {"id": null}, "subject": null},
    "sources": [
      {"kind": "reference", "path": "/order/id", "node": "load", "output": "/body/id"},
      {"kind": "template", "path": "/subject", "text": "Order {{ $input.number }}"}
    ]
  }
  ```

  | Before | After |
  |---|---|
  | `with_parameter(key, ParamValue::literal(value))` | `with_parameter(key, value)` |
  | `with_parameter(key, ParamValue::expression("{{ $input.id }}"))` | `with_expression(key, "$input.id")` |
  | `with_parameter(key, ParamValue::template(text))` | `with_template(key, text)` |
  | `with_parameter(key, ParamValue::reference(node, path))` | `with_reference(key, node, path)` |
  | `{"to": {"type": "literal", "value": 1}}` | `{"data": {"to": 1}}` |

  - Stored workflows are read as before: the server moves them to the new format
    (`schema_version` 3) when it reads them. Published plans stay as they are and
    run as they did.
  - A client that creates a workflow in the old format has to say so with
    `"schema_version": 2`. Without it, and on every update, old parameters are
    refused with their address.
  - An older build cannot read what this one has saved or published. Before
    going back to one, restore the database from before the upgrade.
  - Errors about a parameter carry its address, such as `/rows/0/sku`:
    `EngineError::ParameterResolution::parameter` replaces `param_key`, and the
    reference errors of `WorkflowError` have a `parameter` too.

- **A resource provider is a `Component`.** `Provider` now has
  `Component<Kind = kind::Resource, Config: ResourceConfig>` as its supertrait
  and keeps `Instance`, `Topology`, `create` and the lifecycle hooks. The key,
  the config type and the catalog metadata move to the `Component` impl, the
  same one a credential has. `Action` moves onto `Component` next.

  | Before | After |
  |---|---|
  | `impl Provider for R { type Config = C; type Instance = I; type Topology = T; const KEY = ..; fn metadata() .. }` | `impl Component for R { type Kind = kind::Resource; type Config = C; const KEY = ..; fn metadata() .. }` plus `impl Provider for R { type Instance = I; type Topology = T; .. }` |
  | `ResourceMetadata` | `nebula_metadata::Metadata` (re-exported as `nebula_resource::Metadata`, in `nebula_sdk::integration::resource` and the SDK prelude) |
  | `nebula_resource::key_of` (resource-only) | `nebula_component::key_of`, re-exported as `nebula_resource::key_of` |
  | `R::KEY`, `R::metadata()` with only `Provider` in scope | the same, with `Component` in scope (`nebula_resource::{Component, kind}`) |

  A resource config must now be `DeserializeOwned`, which `Component::Config`
  requires; registration already decoded it, so only configs that never went
  through the factory need `#[derive(Deserialize)]`. `#[async_trait]` stays on
  the `Provider` impl; the `Component` impl has no async methods.
  `#[derive(Resource)]` is unchanged and still emits no `Component` impl.

- **A credential is a `Component`.** The new `nebula-component` crate holds the
  one contract every integration component implements: `Kind`, `Config`, `KEY`
  and `metadata()`. `Credential` now has `Component<Kind = kind::Credential>`
  as its supertrait and keeps only `Scheme`, `State`, `project` and `resolve`.
  `Resource` and `Action` move onto `Component` in the next releases.

  | Before | After |
  |---|---|
  | `impl Credential for X { type Properties = P; const KEY = ..; fn metadata() .. }` | `impl Component for X { type Kind = kind::Credential; type Config = P; const KEY = ..; fn metadata() .. }` plus `impl Credential for X { .. }` |
  | `#[credential] impl X { type Properties = P; .. }` | `#[credential] impl X { type Config = P; .. }` (the macro emits both impls) |
  | `C::Properties`, `Credential::Properties` | `C::Config`, `Component::Config` |
  | `CredentialMetadata` | `nebula_metadata::Metadata` (re-exported as `nebula_credential::Metadata` and in `nebula_sdk::prelude`) |
  | `nebula_credential::key_of` (credential-only) | `nebula_component::key_of`, generic over every kind (re-exported as `nebula_credential::key_of`) |
  | `CredentialAdmissionError::PropertiesSchema`, trace code `CREDENTIAL:PROPERTIES_SCHEMA_INVALID` | `CredentialAdmissionError::ConfigSchema`, `CREDENTIAL:CONFIG_SCHEMA_INVALID` |

  `X::KEY` and `X::metadata()` now need `Component` in scope;
  `nebula_sdk::prelude` exports `Component` and `kind`. `project` and
  `resolve` lost their `where Self: Sized` bounds: `Component` requires
  `Sized`, so `dyn Credential` stays impossible.

- **Metadata errors, the resource key helper and the credential definition
  follow one naming scheme across actions, resources and credentials.** No
  behavior changes; rename at the call site.

  | Before | After |
  |---|---|
  | `ActionMetadataAdmissionError` | `ActionAdmissionError` |
  | `ActionMetadataReadmissionError` | `ActionReadmissionError` |
  | `nebula_action::MetadataCompatibilityError` | `ActionCompatibilityError` |
  | `nebula_resource::MetadataBuildError` | `ResourceAdmissionError` |
  | `nebula_resource::MetadataCompatibilityError` | `ResourceCompatibilityError` |
  | `nebula_metadata::MetadataReadmissionError` returned by `RecordedResourceDefinition::readmit_against` | `ResourceReadmissionError` |
  | `CredentialMetadataAdmissionError` | `CredentialAdmissionError` |
  | `CredentialMetadataReadmissionError` | `CredentialReadmissionError` |
  | `nebula_credential::MetadataCompatibilityError` | `CredentialCompatibilityError` |
  | `ProviderKey` trait, `R::key()` | `nebula_resource::key_of::<R>()` |
  | `AnyCredential::credential_key() -> &str` | `AnyCredential::key() -> CredentialKey` |
  | `CredentialDefinition::name()`, `key()`, `schema()` and the other shared getters | `definition.base().name()` and so on, or the `nebula_metadata::Definition` trait |

  `ProviderKey` leaves `nebula_sdk::prelude`; the typed key is
  `nebula_sdk::integration::resource::key_of`. `ActionMetadata` gains
  `with_description` and `with_links`, so it has every builder method the
  shared `Metadata` has. `nebula_resource` no longer re-exports
  `MetadataReadmissionError`; take it from `nebula_metadata`. Earlier entries
  in this section still name the old error types.

- **A remote action's effect contract is its `RemoteEffectAction::descriptor()`,
  declared once on the type.** A remote action declared its descriptor twice:
  as `ActionEffectContract::Remote(..)` in its metadata and as the instance's
  `descriptor(&self)`, and `RemoteEffectInstanceFactory::new` checked that the
  two matched. `descriptor` is now an associated function,
  `fn descriptor() -> Result<RemoteEffectDescriptor, RemoteEffectDeclarationError>`
  (both builders' errors convert into the new `RemoteEffectDeclarationError`,
  so it is written with `?`), and the factory stamps it as the definition's
  `Remote` contract. The action's metadata declares no effect contract: a
  remote action whose metadata declares one is refused with
  `ActionMetadataAdmissionError::EffectContractOnRemoteAction`, and metadata
  that declares a `Remote` contract on any factory with
  `RemoteEffectContractInMetadata`. `RemoteEffectContractRequired` and
  `RemoteEffectDescriptorMismatch` are removed; an invalid descriptor is
  `RemoteEffectDeclaration(..)`. Migrate by deleting the
  `.with_effect_contract(ActionEffectContract::Remote(..))` call and the
  instance's descriptor field, and returning the descriptor from
  `descriptor()`.

- **`KindActivator::with_metadata` and `KindActivator::configurable_with_metadata`
  are removed.** They let a caller pass resource metadata next to the provider
  type, so one type could be registered with metadata other than its own. A
  resource's metadata is `Provider::metadata()`; use `KindActivator::new` or
  `KindActivator::configurable`, and declare another provider type for an entry
  with different metadata.

- **`nebula_core::CredentialLike` and `nebula_core::ResourceLike` are removed.**
  Each declared a `KEY_STR` constant that nothing implemented or read; a
  credential's identity is `Credential::KEY` and a resource's is
  `Provider::KEY`. Code that named either trait has no replacement to migrate
  to: the traits carried no behavior.

- **An action declares its key once, as `Action::KEY`; its metadata carries no
  key, and its admitted form is `ActionDefinition`.** An action wrote its key
  inside `ActionMetadataDraft::new(action_key!("x"), name, description)`, the
  only place it was declared, so the key of a type was known only after its
  metadata was built. `Action` now has `const KEY: &'static str`, and
  `Action::metadata` returns the keyless `ActionMetadata` (formerly
  `ActionMetadataDraft`): `ActionMetadata::new(name, description)` and
  `try_new(name, description)`. Every typed factory stamps `Action::KEY` at
  admission. `nebula_action::key_of::<A>()` is the typed `ActionKey` of an
  action type; it checks the literal at compile time. `#[derive(Action)]` and
  `simple_action!` emit `KEY` from their `key` argument and check it where the
  action is declared, so code written with them needs no change.

  | Before | After |
  |---|---|
  | `ActionMetadataDraft` | `ActionMetadata` (keyless) |
  | admitted `ActionMetadata` | `ActionDefinition` |
  | `RecordedActionMetadata` | `RecordedActionDefinition` |
  | `ActionFactory::metadata()`, handle and adapter `metadata()` | `definition()` |
  | `InstanceFactory::new(metadata, action)` | `InstanceFactory::new(action)` |
  | `ActionRegistry::register_stateless_instance(metadata, action)` | `register_stateless_instance(action)` |
  | `RemoteEffectInstanceFactory::new(metadata, action)` | `RemoteEffectInstanceFactory::new(action)` |
  | `EventSource::action_metadata()` with a key | `EventSource::ACTION_KEY` plus keyless `action_metadata()` |

  One type is one catalog entry, on every path. The shared-instance factories
  no longer take metadata from the caller: `InstanceFactory` and
  `RemoteEffectInstanceFactory` read `Action::KEY` and `Action::metadata()`
  like every typed factory, so a registration cannot give a type a second key
  or a different interface. To expose one implementation under another key or
  version, declare a new type for that entry; `nebula_action::stateless_entry!`
  declares one that delegates execution to an existing stateless action.
  Migrate a hand-written action by moving the key literal from its metadata
  constructor to `const KEY`.

- **A credential's metadata carries no key, and its admitted form is
  `CredentialDefinition`.** `Credential::KEY` was already the credential's
  identity, yet `Credential::metadata` repeated it in
  `CredentialMetadataDraft::new(credential_key!("x"), name, description)`, and
  the registry compared the two at run time. `Credential::metadata` now returns
  `CredentialMetadata`, an alias of the shared `nebula_metadata::Metadata`:
  `CredentialMetadata::new(name, description)` and `try_new(name, description)`.
  The registry stamps `Credential::KEY` at admission, so a catalog entry cannot
  name another credential. `nebula_credential::key_of::<C>()` is the typed
  `CredentialKey` of a credential type; it checks the literal at compile time
  and does no validation at run time.

  | Before | After |
  |---|---|
  | `CredentialMetadataDraft` | `CredentialMetadata` (keyless, alias of `nebula_metadata::Metadata`) |
  | admitted `CredentialMetadata` | `CredentialDefinition` |
  | `RecordedCredentialMetadata` | `RecordedCredentialDefinition` |
  | `CredentialRegistry::metadata(key)` | `CredentialRegistry::definition(key)` |
  | `AnyCredential::metadata()` | `AnyCredential::definition()` |

  `RegisterError::MetadataKeyMismatch` and `DispatchError::MetadataKeyMismatch`
  are removed: the mismatch they reported can no longer be written. For the
  same reason `PluginError::ComponentKeyMismatch` and
  `PluginError::InvalidComponentKey` (codes `PLUGIN:COMPONENT_KEY_MISMATCH`,
  `PLUGIN:INVALID_COMPONENT_KEY`) are removed for credentials and resources: an
  invalid `KEY` literal is a compile error, and a definition's key is the
  component's own. Migrate a credential by dropping the key argument of its
  metadata constructor; code written with `#[credential(...)]` needs no change.

- **A resource declares its key once, as `Provider::KEY`, and authored
  metadata is no longer called a draft.** A resource wrote its key twice, in
  `Provider::key()` and again in the `ResourceMetadataDraft` it returned, and
  the two were compared only when the factory admitted the definition
  (`MetadataBuildError::KeyMismatch`). `Provider` now has
  `const KEY: &'static str` instead of `fn key()`; `R::key()` still returns the
  typed `ResourceKey` through the blanket `ProviderKey` trait, and an invalid
  literal fails compilation, at the declaration for a type that uses
  `#[derive(Resource)]` or `no_credential_slots!`. `Provider::metadata` returns
  `ResourceMetadata`, an alias of the shared `nebula_metadata::Metadata`
  (formerly `MetadataDraft<K>`), which carries neither a key nor a key type
  parameter: `ResourceMetadata::new(name, description)` and
  `try_new(name, description)`. The factory stamps `Provider::KEY`, so an
  admitted definition cannot name another resource.

  Renames, with no behavior change beyond the key:

  | Before | After |
  |---|---|
  | `nebula_metadata::MetadataDraft<K>` | `nebula_metadata::Metadata` |
  | `MetadataDraft::bind_schema(schema)` | `Metadata::bind(key, schema)` (span `metadata.bind`) |
  | `nebula_metadata::BaseMetadata<K>` | `BaseDefinition<K>` |
  | `nebula_metadata::RecordedBaseMetadata<K>` | `RecordedBaseDefinition<K>` |
  | trait `nebula_metadata::Metadata` | trait `Definition` |
  | `ResourceMetadataDraft` | `ResourceMetadata` (keyless) |
  | admitted `ResourceMetadata` | `ResourceDefinition` |
  | `RecordedResourceMetadata` | `RecordedResourceDefinition` |
  | `ResourceFactory::metadata()` | `ResourceFactory::definition()` |
  | spans `metadata.construct_draft`, `metadata.try_construct_draft` | `metadata.construct`, `metadata.try_construct` |

  `MetadataBuildError::KeyMismatch` is removed. Migrate a provider by replacing
  `fn key() -> ResourceKey { resource_key!("x") }` with
  `const KEY: &'static str = "x";`, `ResourceMetadataDraft::new(key, name, desc)`
  with `ResourceMetadata::new(name, desc)`, and importing `ProviderKey` where
  `R::key()` is called. `ActionMetadataDraft` and `CredentialMetadataDraft`
  keep their public shape in this change and move to the same model and naming
  next.

- **The OAuth PKCE verifier is encrypted at rest.** `oauth_states` held each
  pending sign-in's `code_verifier` in plaintext, so anyone who could read the
  table held the PKCE half of every in-flight authorization-code exchange.
  Migration 0015 replaces the column
  with `code_verifier_envelope`, sealed by the identity-secret codec (the
  TOTP-seed key) with AAD binding the provider and state. The migration drops
  the short-lived pending states, so sign-ins in flight during the upgrade must
  restart. `SqliteOAuthStateRepo::new` and `PgOAuthStateRepo::new` now take the
  `IdentitySecretCodec`; `AuthPersistence` passes it.

- **Tenant-bound storage handles refuse worker-global sweeps.** The
  `nebula-tenancy` decorators passed scope-free methods straight to storage,
  so a tenant-bound handle could claim, reclaim or clean up every tenant's
  control commands, list every tenant's due executions with their state, or
  list every tenant's active webhooks. `ScopedControlQueue::claim_pending*`,
  `reclaim_stuck` and `cleanup`, `ScopedExecutionStore::list_due_timers` and
  `ScopedWebhookActivationStore::list_all_active` now return
  `StorageError::ScopeViolation` without reaching storage. Run the control
  consumer, timer sweep and webhook bootstrap on the raw ports, as the worker
  and server composition roots already do.

- **Leftover job-dispatch routing and leased resume are removed.** They had
  no caller once the job-dispatch channel was gone. `nebula-engine` drops the
  `daemon::routing` module with `RoutingResolver`, `DefinitionRoutingResolver`,
  `DispatchRoute` and `RoutingError`, and `WorkflowEngine::resume_execution_leased`;
  resume through `WorkflowEngine::resume_execution` or the durable control
  queue instead.

- **The unused job-dispatch control channel is removed.** Nothing in production
  constructed it: starts, resumes and restarts already flow through the durable
  control queue, and abandoned turns through `TurnRecovery`. The `nebula-orchestrator` crate is deleted, along
  with `nebula-engine`'s `EngineExecutionSink`; `nebula-storage-port` drops the
  `JobDispatchQueue` port, `JobDispatchMsg`, `JobClaim`, `JobClaimToken`,
  `TurnHandoff`, `TurnHandoffLease`, `TurnAcceptance` and
  `ExecutionTurnHandoff::accept_turn` (`ClaimGeneration` moves next to
  `ControlClaimToken`); `nebula-storage` drops the `InMemoryJobDispatchQueue`,
  `SqliteJobDispatchQueue` and `PgJobDispatchQueue` adapters; the
  `nebula_orchestrator_*` metric names are removed. Migration 0014
  drops the `job_dispatch_queue` table; the persisted observation vocabulary
  keeps decoding historical job-dispatch sources.

- **Execution snapshots hold each node output once.** A successful node
  attempt no longer keeps an inline copy of the output that the node's
  checkpoint evidence already records. Every node commit rewrites the whole
  execution state, so this roughly halves what each commit writes and a run
  now reaches the 16 MiB durable checkpoint ceiling at about twice the output
  volume. `nebula-execution` adds `AttemptOutcome::CheckpointedSuccess` and
  `NodeAttempt::complete_checkpointed_success`; `NodeAttempt::is_success` now
  means "finished without a failure record". The execution detail API still
  returns the attempt's output, read from the checkpoint evidence. Snapshots
  written earlier keep their copies and still resume.

### Added

- **A model can fill in fields.** The new plugin `ai` (`nebula-plugin-ai`) is linked
  into the server and the worker.
  - `ai.model` is the resource: a model behind the interface of Anthropic or of
    OpenAI, which many other services and local servers offer too, with at most one
    credential.
  - `ai.ask` is the action: instructions, a context and the fields to fill in, with
    the kinds and limits of the form of `core.ask`. The answer passes the check that
    the answer of a person passes. If it does not fit, the model is told why and
    asked again, three times in all.
  - An answer is recorded, so a run that goes on after a crash does not ask again.
- `HttpTransport::with_api_key_as_bearer` of the SDK sends an API key as a bearer
  token, for a resource whose configuration says that its provider reads it there.
- **A run says what it waits for.** In `GET .../executions/{exec}` a node that is
  `waiting` has `wait`: its `kind` (`timer`, `webhook`, `question` or `execution`),
  `until` if the wait ends by itself, and `question_id` for a question.
- **A workflow can ask a person.** `core.ask` puts a question to people and waits,
  for days if need be, without holding a place on a server. The person takes one of
  the choices, may add a comment, and the execution goes on along the port of that
  choice. Without an answer in time it goes on along `no_answer`, and fails if
  nothing is connected there. The question can name the people, by user id or by
  e-mail address; without names everybody who may run workflows can answer.
  - A client lists the open questions with `GET .../questions` (`for=me` for one's
    own), reads one with `GET .../questions/{id}` or
    `GET .../executions/{exec}/questions/{node}`, and answers with
    `POST .../questions/{id}/answer`. The first answer counts: whoever is late gets
    `409` with `question-not-open` and the answer that was given.
  - Only people answer, no program does. A personal token needs the scope
    `executions:answer`.
  - `nebula_engine_questions_total` counts what was asked, answered, expired and
    lost.
- **Questions in the desktop client.** `nebula-client` lists the questions that wait for
  you, shows the form with its proposal, and answers. What the server refuses is
  marked beside its field. A run that waits for an answer leads to its question.
- **A person can answer with a form.** `core.ask` 1.1.0 has `fields`: texts, whole
  numbers, numbers, amounts of money, dates, one of several, yes or no, each with a
  label, a help, limits and whether it is required. `proposal` says what stands in
  the form at first, and may come from an expression: a value that does not fit its
  field is left out. The answer is checked by the schema of the form, and `422` names
  each field that does not fit (`/values/<field>`). The nodes behind the question
  find the values in `values`. A choice with `skip_form` needs none.
  - `GET .../questions/{id}` has `form`, in the format of the catalog, and `proposal`;
    a list has `has_form`. `POST .../questions/{id}/answer` takes `values`.
  - In Rust: `Question::with_form`, `QuestionChoice::without_form` and `FormDesign`
    of `nebula-schema`, all in `nebula_sdk::action`.
- **A gate holds what stands behind it.** A node behind `core.ask` runs only if the
  answer leads there, whatever else it is connected to. A payment may take the
  invoice from a node before the question, and is not made when the person
  declines. An action of your own becomes a gate with `ActionMetadata::as_gate()`,
  in a new version line: otherwise its workflows have to be activated again after
  the update.
- **An action of your own can ask.** `nebula_sdk::action` has what it takes:
  `ActionResult::Wait` with `WaitCondition::Question`, `Question`, `QuestionChoice`,
  `Assignee`, `PortKey` and `port_key!`.
- **An expression knows its run.** `$execution.id` and `$workflow.id` hold the ids,
  for a link to the run in a message.

- **The operation ledger says what an effect without an answer was.** Until now a
  write whose answer was lost left only a digest: enough to refuse another request in
  its place, not enough to see what was asked. The journal of a node now records the
  operation, its version and its place (the resource, its credential ids and the
  fingerprint of its configuration), and keeps the request itself, encrypted, until
  the answer is known. The write that records the answer erases the request.
  - Each request has its own key, derived from `NEBULA_CRED_MASTER_KEY` and the
    address of the ledger row, so an envelope copied to another row does not open.
  - A recorded read, a session, a request over 64 KiB and a request with a secret are
    only digested, as before. A field of a secret type is recognized by itself; an
    operation that holds a secret elsewhere says so with `Operation::holds_secret`,
    and an HTTP request with `Request::carries_secret`.
  - If the key cannot be loaded, a new write waits for a later turn, and nothing is
    recorded or sent.
  - `OperationLedger::read_effect` reads the record and `RequestVault::open` decrypts
    the request. Nothing sends a write from its kept request yet, and no screen or API
    route shows it.
  - `nebula-crypto` adds `EncryptionKey::derive_subkey` (HKDF-SHA256) and
    `EncryptionKey::random`.

- **A form can ask for a saved component at any place.** `nebula-schema` has the
  field `use`: it takes a connection or a login of one type, or of every type that
  offers an ability, also inside a group, a list row or a chosen variant
  ([contract](crates/schema/docs/FORM_SCHEMA.md#document)). The parameters of a node
  keep the choice in `sources`, as `{"kind": "use", "path": .., "id": .., "of": ..}`.
  It never stands in `data`, and no expression can make one. This is the first step
  towards components without separate slots. Nothing opens such a component yet, so
  `/validate` and an activation refuse a node that chooses one, with
  `use.unsupported`; a node still binds a slot. The wire version of a schema is now
  4, and an older build refuses the plan of an action that has such a field.

- **A node can be moved to a new version of its action.** After an update of the
  server that brought another major version of an action (before 1.0 another
  minor one), a workflow with it had to be activated again, and where the
  parameters were called or grouped in another way, somebody typed them in anew.
  Now the author of the action says what became of the older parameters, and the
  server does it.
  - An action says it next to its version: `ActionMetadata::with_upgrade` or
    `#[action(upgrades = ..)]` with an `ActionUpgrade::from_version(..)` for each
    older version. The steps move a value, give it its new name, write one that is
    missing, or remove one. Expressions, templates and references move along, and
    the rows of a list are addressed with `*`. The steps are checked against
    the form of the action when the plugin is loaded, and
    `nebula_action::testing::upgrade_parameters` runs them in a test of the plugin. See
    [A new version of an action](crates/action/README.md#a-new-version-of-an-action).
  - `outdated_nodes` in the read of a workflow names the nodes that were filled in
    for another version, and whether their action says how to move them.
  - `POST .../workflows/{wf}/nodes/{node}/upgrade` answers with the new parameters,
    what was done and what is left to fill in. Nothing is saved unless the request
    says `apply`; then the result is a draft beside the activated version, with the
    new `form_version`, and an `interface_version` of another line becomes the new
    version too. With `to_version` of the preview, a server that was updated in
    between refuses the request. A value that no step can decide about stays, and
    the answer says so.
  - An activation writes the version into every enabled node as `form_version`. A
    node of an older version keeps the older one for as long as the steps would
    change it or have something for a person to look at, so it can be moved after
    the activation too. For a workflow that an older server activated, the server
    reads the versions from the activated plan. A node that has no version there
    either, because it was never activated, and asks for no `interface_version` is
    not listed, and the request has to name `from_version`. An editor
    that fills in a node with the form of `GET /actions/{key}/form` can write the
    `version` of that answer.
  - The desktop client shows the outdated nodes, what will change and what is left,
    and saves after that.
  - Slots, ports and connections are not moved, and neither are triggers.

- **A version that a node or a trigger asks for stands for its line.** With
  `interface_version` 1.2.0 a workflow could only be activated on a server that had
  exactly 1.2.0. Now any 1.x will do (before 1.0, any 0.2.x for 0.2.1), as for the
  start of a workflow that another build activated. A server of version 0.46 or
  older refuses such a workflow if its own version is not the exact one.

- **PostgreSQL in a workflow.** The new plugin
  [`postgres`](crates/plugin-postgres/README.md) has the resource
  `postgres.database`, whose connections all runs share, and two actions:
  `postgres.query` reads and cannot change data, `postgres.execute` changes data
  in a transaction of its own.
  - Values are parameters. The SQL takes no expression, so a value cannot change
    what a statement does.
  - A mistake in a node names its field and the character in the SQL. An error
    never quotes the server, whose texts can hold data.
  - A lost connection repeats only what certainly did not happen.
  - A database in a private network needs `NEBULA_POSTGRES_PRIVATE_NETWORK=allow`
    on the server and on each `nebula-worker`. It is apart from
    `NEBULA_HTTP_PRIVATE_NETWORK`.

- `PoolProvider::pool_defaults`: a kind of resource sets the pool settings that a
  row starts from. `nebula_resource::resolve_host` looks a host up under an
  `AddressPolicy`, for a resource that opens its own connections.

- **A workflow can be edited while it runs.** Every save turned it off until
  somebody activated it again, so its schedule and its webhooks stood still while
  its author worked on it. Now the saved workflow is a draft, and starts go on
  using the activated version until the draft is activated.
  - `has_draft` in the list and the read of a workflow says that the saved
    workflow is another one than the activated version.
  - `GET .../workflows/{wf}` answers with what was saved last, and the new
    `GET .../workflows/{wf}/active` with what starts use, to compare the two.
  - `DELETE .../workflows/{wf}/draft` goes back to the activated version. A save
    cannot do that in every case, because it keeps what its body does not name.
  - `POST .../workflows/{wf}/deactivate` turns a workflow off. Executions that
    have begun go on, and the saved workflow stays.
  - `state` is about the activated version. An activation publishes what was saved
    last, so a workflow that `needs_activation` and has a draft gets the draft.
  - A webhook of an activated workflow is registered for a trigger of the activated
    version, because that is what its calls start.
  - The desktop client says that saved changes are not published yet, and has
    buttons to unpublish a workflow and to return to the published version.
  - A server without this change does not know drafts: it shows the activated
    version instead, and a save or an activation there replaces the draft. Do not
    edit workflows while such a server still answers, and activate the drafts or
    keep a copy of them before a rollback.

- **An execution that had begun goes on after an update of the server.** It
  belonged to the build that started it, so after an update every execution that
  waited for a timer, a signal or a worker stood still for good, and could not
  even be cancelled. Now a worker of the new build takes it over when something
  has been due for it for about a minute, such as a timer or an answer, and no
  worker of the old build has come.
  - The condition is the one that a workflow has to start on another build: no
    component has another major version, other effects, a changed result or
    another slot. A node in the middle of its work, that is one that has made a
    call or finished a step and does not only wait for a timer or a signal, also
    needs the very same version of its action and its resources, so that nothing
    is done twice.
  - The workflow version, the input and the resources and credentials that were
    chosen at the start stay. The journal has a new entry `build_changed`.
  - An execution that cannot go on stays as it is, and a worker of its own build
    can still finish it. `GET .../executions/{exec}` names the reasons in
    `blocked_by`, and the log has a warning once something is due for it.
  - A worker of any build takes a cancel. Only if it cannot read the saved state
    of the execution does the cancel wait for a build that can.
  - After a rollback it works the other way too, if the older build has this
    feature. A build without it neither goes on with nor cancels the executions
    that the new build took over: they wait until a build with this feature runs
    again.

- **A node can use two resources of one kind**, such as the database to copy
  from and the one to copy to. An action declares a `#[resource]` field for each,
  and a workflow fills every slot with a resource of its own. Such a node failed
  before with "the node binds several stored resources of this kind".
  - `GET /actions/{key}/resource-slots` lists the slots of an action with the
    type of the resource, whether it is required and what it is for, so an editor
    can offer the resources that fit.
  - The record of a failed node says which of them failed: "[postgres.pool, slot
    `target`] …".
  - In Rust, `ResourceHandle::for_slot` and `slot`, `OperationError::slot`,
    `ActionContextExt::resource_handle_by_slot` and
    `TestContextBuilder::with_resource_slot`. An action that has one slot of a
    kind stays as it is.

- **The list of workflows shows which ones need a new activation.** After an upgrade of the
  server nobody could see which workflows needed a new activation until one of
  them was started. `GET /orgs/{org}/workspaces/{ws}/workflows` and the read of
  one workflow now answer with a `state`:
  - `inactive`: no version is activated.
  - `active`: a version is activated and fits this build.
  - `needs_activation`: another build activated it, and something that it uses
    has changed. `errors` names the places to check, in the shape that a refused
    start has. The list gives the first three of them, the workflow itself all.

  The check stores nothing and starts nothing. It does not look at the resources
  and credentials of the workflow: a start is still refused if one is gone.
  `state` is absent if the server cannot tell. The desktop client shows the state
  under the name.

- **A resource stops calling a service that does not answer.** While a service
  was down, every node that needed it called it, waited for a timeout, and tried
  again. After five calls in a row without an answer the resource now holds the
  next ones back: they wait, at most ten seconds, while one request at a time
  tries the service, after one second at first and never more than ten apart.
  The first answer lets everybody through.
  - A node held back for longer fails with "the service does not answer; calls
    to it are paused until it does". Nothing was sent, so a retry policy runs it
    again, a node that writes too.
  - An error of the service itself is an answer. For an HTTP API a failed or lost
    connection, `502`, `503`, `504` and `521` to `524` count as silence, a `500`
    does not, so one broken endpoint does not stop the calls to the others.
  - The resource's status is `failed` with the reason `temporary` until a call is
    answered.
  - It is on for every resource. An author changes the numbers with
    `ResiliencePolicy::recovery_gate`, turns it off with
    `without_recovery_gate`, and marks a failed call that the service did answer
    with `OperationError::interrupted(..).answered()`.
  - `ManagedResourceView::gate_state` and the counters
    `nebula_resource_circuit_breaker_opened_total` and
    `nebula_resource_circuit_breaker_closed_total` show it to a host.

- **A credential can be limited to some hosts.** Whoever could edit a workspace
  could bind any credential of it to a resource that points at a host of their
  own, and collect the secret there.
  `PUT /orgs/{org}/workspaces/{ws}/credentials/{cred}/hosts` now sets a list such
  as `["api.example.com", "*.example.org"]`. A resource that would send the
  credential elsewhere does not start, and a running one stops and says so in
  `.../resources/{res}/status/failures`.
  - An editor can set the first list and shorten it. Only a workspace
    administrator can lengthen or drop it, and a token needs the new scope
    `credentials:hosts` for that. An update, a new login and a renewal of the
    credential keep the list.
  - `http.api` and every resource on the SDK's `HttpConfig` name the host of their
    base URL. The author of another resource implements
    `ResourceConfig::credential_hosts` or writes
    `#[config(credential_hosts = my_hosts)]`. A resource that does not, and an
    action with a credential slot of its own, refuse a credential that has a list
    and work as before with one that has none. So do the option and field sources
    of a form (`WithCredential`): `.../options` and `.../fields` answer 400 with
    the code `credential.limited`.
  - The list does not cover the requests of the credential type itself, such as
    the renewal of a token.
  - Update every server and worker before you set the first list. An older build
    cannot read a credential that has one; its other credentials are not touched.
    No migration is needed.

- **A failed resource says why.**
  `GET /orgs/{org}/workspaces/{ws}/resources/{res}/status/failures` answers with
  what has to happen before the resource can serve again: `credential_missing`,
  `credential_login_required`, `credential_busy`, `credential_unusable`,
  `settings_refused`, `temporary` or `installation`, with the credential slot it
  is about, a text to show and the number of workers that report it. It needs
  `resources:read`, as the status does. The worker publishes the reason with the
  status (migration 0018).

- **The settings of a stored resource can be read back to edit them.**
  `GET /orgs/{org}/workspaces/{ws}/resources/{res}/config` answers with what an
  update takes: the config, credential bindings, topology, resilience override
  and version. It needs `resources:write`; the other reads of a resource still
  carry no settings. A value that the kind has made a secret or dropped since the
  resource was saved is left out and listed in `withheld`, and a config that no
  longer fits the kind is returned to be repaired.

- **GitHub, Google, Microsoft and Slack have credential types of their own**:
  `github.oauth2`, `google.oauth2`, `microsoft.oauth2` and `slack.oauth2`, from
  four new plugins in `nebula-plugin-services`. The form asks for the client ID,
  the client secret and the scopes, no longer for addresses. `http.api` has a slot
  for each. Other providers keep the `oauth2` type.
  - Set `NEBULA_CRED_CALLBACK_URL` on the server to the page the services send the
    browser back to. Without it these logins fail with
    `oauth.callback_url_not_configured`.
  - Integration authors describe a service with `OAuth2Service`, now in
    `nebula_sdk::integration::credential` with an example.

- **A credential shows whose account it is.** A user with two GitHub credentials
  could tell them apart only by the names they gave them. A credential in the API
  now has `account`, such as the login at GitHub, the workspace at Slack and the
  address at Google and Microsoft. It is read at the login; credentials stored
  earlier have it after the next one.
  - `github.oauth2` and `slack.oauth2` can be tested:
    `POST .../credentials/{cred}/test` asks the service whether it still takes the
    token, and answers with `account`.
  - Google and Microsoft are now also asked for the identity of the user, with
    `openid email` and `openid profile`. Their consent page says so.
  - Integration authors describe the question with `OAuth2Whoami`.

- **A token that a service refuses is renewed.** A service can stop taking a
  token before its expiry, and every node that used it failed until that expiry
  came or somebody refreshed the credential by hand. Now a `401` from the service
  makes the credential due: the server renews it within 30 seconds, and a node
  with a retry policy runs again after 40, a `POST` too. Nothing changes for a
  credential that cannot be renewed, such as an API key: the node fails with
  `401 Unauthorized`. Neither does it for a token younger than five minutes.
  - It works in `http.request` and in the SDK's HTTP client. An answer taken with
    `accept_rejections` renews nothing.
  - An author of another client returns `OperationError::credential_refused`.
  - The refusals are counted as `reason="refused"` in
    `nebula_resource_credential_admission_denied_total`.

- **The catalog says which credentials a resource type takes.**
  `GET /resource-types/{key}/credential-slots` lists the slots with the
  credential type of each, whether it is required, and whether the slots are
  alternatives, so an editor can offer the credentials that fit.

- **The first ready resource: an HTTP API.** The new `http` plugin
  (`nebula-plugin-http`) is linked into the server and the worker.
  - `http.api` is the resource: a base URL, limits of a request and at most one
    credential of the types `bearer_token`, `api_key`, `basic_auth` and `oauth2`.
    Every run that uses it shares its connections.
  - `http.request` is the action: a method, a path, a query, headers and a body
    in; the status, the headers and the body out.
  - It connects to public addresses only. `NEBULA_HTTP_PRIVATE_NETWORK=allow` on
    the server and on `nebula-worker` opens the network they run in.
- **A resource or an action can take a built-in credential type.** The `core`
  plugin contributes `api_key`, `basic_auth`, `bearer_token`, `oauth2` and
  `signing_key`, and a plugin that uses one of them declares a dependency on
  `core`. A workflow plan with such a slot was always refused before, because no
  plugin was allowed to contribute a type outside its own namespace.
- `bearer_token` credentials can be stored: the server and the worker register
  the type.
- `#[credential(optional)]` on a `CredentialSlot` field: a stored resource may
  leave the slot unbound. A slot that was bound and lost its credential is still
  refused.
- `Error::with_detail` of `nebula-resource`: a static text for whoever runs the
  workflow, next to the message, which is for logs.
- `KindActivator::with_one_credential`: the credential slots of the kind are
  alternatives, such as a token or a login, and a stored resource that binds two
  is refused when it is saved.
- The HTTP adapter of `nebula-sdk`:
  - `AddressPolicy::PublicOnly` with `HttpTransport::with_address_policy`: a call
    never connects to a private, loopback or link-local address, also when a
    public name resolves to one.
  - `HttpTransport::with_api_key_header` names the header of an API key.
  - `Request::accept_rejections` gives the action the answer of a refused call
    (404, 422 and other permanent 4xx) instead of an error.
  - `Request::header` takes a name known only at run time.

- `Manager::install_credential_row` puts new credential material into a running
  row, and `ManagedResourceView::installed_credential` says which one it holds.

- `Topology::lease_capacity` and `Topology::single_instance`, both with
  defaults. The first tells the framework how many leases a row hands out at
  once; the second that it must never have two instances open.

- **Conditions and dependent options in the rows of a list.** A record with
  `visible_when`, `required_when` or `depends_on` can be the item of a `Vec`, and
  each row reads its own fields. The form document names the row with the segment
  `*`, as in `/to/*/kind`, and its version is 2
  ([rule 3 for clients](crates/schema/docs/FORM_SCHEMA.md#client-rules)).

- **Rules between the fields of a form.**
  `#[schema(at_least_one(subject, body), exactly_one(file, url))]` on a record,
  `before(start, end)` for values that must go in order, and
  `rule(C, message = "..")` for any other condition. The server checks them
  wherever the record stands, and the form document carries them as `rules` with
  the author's message
  ([authoring](crates/schema/docs/FORM_SCHEMA.md#authoring)).

- **Updating a record without clearing it by accident.** A field of type
  `Patch<T>` asks whether to leave the stored value, clear it or write a new one,
  and an expression without a result fails the node instead of clearing anything
  ([authoring](crates/schema/docs/FORM_SCHEMA.md#authoring)).

- **Shared form fields, written once.** `#[serde(flatten)]` puts the fields of one
  struct, such as paging or a time range, into the form of every action that needs
  them, with their labels, conditions and rules
  ([authoring](crates/schema/docs/FORM_SCHEMA.md#authoring)).

- **Options that depend on the rest of the form.** A record says with
  `#[property(within(temperature(display(visible_when(..)))))]` when a field of a
  struct inside it applies, for example an option that only some models take.
  Before, a condition could read only the fields next to its own
  ([authoring](crates/schema/docs/FORM_SCHEMA.md#conditions-on-the-fields-of-a-nested-struct)).

- **Keys and certificates keep their lines.** `display(widget = textarea)` works on
  a secret and on a list of texts too, so a form can take a private key as it is.
  The extra root certificates of the `http.api` resource use it: their form had
  one line for each, which breaks a PEM text.

- **Dates, times and exact numbers in forms.** A `NaiveDate`, `NaiveTime` or
  `DateTime` member of a derived schema is a text that the server checks, and
  `#[property(validate(format = decimal))]` does the same for a `String`, also
  with `date`, `time`, `date_time`, `duration`, `int64` and `uuid`
  ([formats](crates/schema/docs/FORM_SCHEMA.md#dates-times-and-exact-numbers)).
  `core.delay` now refuses a wrong `datetime` before the node runs.

- **Forms for credentials, actions and resources.** `ValidSchema::form()`
  describes a configuration as ordered fields with labels, groups, widgets,
  constraints and visibility conditions
  ([contract](crates/schema/docs/FORM_SCHEMA.md)). The API serves it from
  `GET /actions/{key}/form`, `GET /credentials/types/{key}/form` and
  `GET /resource-types/{key}/form`, which also has `topology_form`.
  `GET /resource-types` lists what can be created.
- `#[property(display(visible_when(..)), input(required_when(..)))]` declares
  conditional fields in `#[derive(Schema)]`.
- **Form fields load their options from the server.**
  `#[property(options(source = S, depends_on(..)))]` names an `OptionSource`,
  whose options a form asks for at
  `POST /orgs/{org}/workspaces/{ws}/actions/{key}/options` or
  `.../resource-types/{key}/options`. A load may take 10 seconds, and a workspace
  runs at most 8 at once. An action, resource or credential whose form names a
  source that is not available to it fails admission.
- **The form of a stored credential can be filled in.** An update takes the whole
  `data`, but nothing told what was in it. `GET .../credentials/{cred}/data` returns
  it without the secrets and names their places, which have to be entered again. It
  is kept in the encrypted payload from the next save on: until then `data` is
  `null`. An older server reads such a credential and drops the settings when it
  renews it.
- **A refused credential or resource names its fields.** Both answers said only
  that the data as a whole was wrong. `errors` now has a pointer for each refused
  field, such as `/data/api_key` or `/config/retry/delay_ms`, with the code of the
  rule and a text of the API. A submitted value still never comes back, nor does a
  key that a credential's form does not have.
- **A refused parameter says what is wrong with it.** Activation and `/validate`
  said only `expected <valid-parameter-contract>` for every mistake. An entry now
  has the code of the broken rule in `rule` and its text in `detail`, for each
  field, and the settings of a trigger are reported by field too.
- **Labels of the values chosen before.** A form that opens with a stored value
  sends it as `chosen` and gets its option back, so it shows the name of a channel
  and not its id. A source with several pages looks it up in
  `OptionSource::find_chosen`.
- **Form options listed with the credential of the node.** A source with
  `type Access = WithCredential<C>` gets the credential that the form has chosen
  for the slot of type `C`, so a form can offer the channels or the tables of an
  account. The form sends its id in `credential_bindings`, and the new
  `GET /actions/{key}/credential-slots` lists the slots of an action. Whoever may
  edit the workflow sees the list; the credential stays on the server
  ([contract](crates/schema/docs/FORM_SCHEMA.md#loading-with-a-credential)).
- **Forms with fields that are known only at run time**, such as a row of the table
  that the user chooses. `#[property(fields(source = S, depends_on(..)))]` on a
  map names a `FieldSource`, and a form asks for its fields at
  `POST /orgs/{org}/workspaces/{ws}/actions/{key}/fields` or
  `.../resource-types/{key}/fields`, within the same limits as options.
- **Key-value lists.** `#[property(display(widget = key_value))]` shows a `Vec` of
  two-field records as a table of keys and values, and
  `validate(unique_by(key))` refuses a repeated key. `core.set_fields` uses the
  widget for its assignments.
- **Files as values.** `nebula_schema::File` (also in `nebula_sdk::prelude`) has a
  name, a content type, and up to 512 KiB of content or an `http(s)` URL. As a
  member of an action's input it is a `file` field of the form. A `file` field no
  longer takes an arbitrary string, and the server checks the type and the size
  that the field declares: `validate(file(accept = ".pdf,image/*", max_size = ..))`.
- **A form field for any JSON value.** `Property::json` declares it and
  `#[derive(Schema)]` uses it for `serde_json::Value`. The core actions that took
  free data through a `dynamic` field (`core.set_fields`, `core.delay`, the date
  and array actions) use `json`; the values they accept stay the same.

- **The worker backs off when idle and wakes on enqueue.** An idle control
  consumer doubles its poll delay after each empty claim, up to a ceiling
  (default ten poll intervals, so one claim a second instead of ten), and
  claimed work, a finished dispatch or reclaimed rows reset it. On PostgreSQL
  every control-queue insert sends `NOTIFY nebula_control_queue` in its
  transaction and the worker claims as soon as it hears it; the poll stays the
  source of truth, so a lost notification only costs latency. Without a
  notification (SQLite, and the server's in-process worker) a command enqueued
  while the consumer is idle can now wait up to the ceiling. New worker
  variables `NEBULA_WORKER_CONTROL_POLL_INTERVAL_MS`,
  `NEBULA_WORKER_CONTROL_IDLE_POLL_MAX_MS` and
  `NEBULA_WORKER_CONTROL_BATCH_SIZE` set the poll interval, the idle ceiling
  and the claim batch size, and invalid values fail startup.

- **Opt-in retention for finished executions.** Set `API_EXECUTION_RETENTION`
  (for example `30d`, from `1h` to `36500d`) and the server deletes executions that
  finished more than that long ago, with their journal, node results, queued
  commands and other child rows, once at startup and then hourly in batches of
  500. Unset or `0` keeps executions forever, as before. Live executions and
  executions holding a revision in an unexpired rollback window are never
  deleted. `nebula-storage-port` adds the deployment-wide `ExecutionRetention`
  port, implemented by the SQLite, PostgreSQL and in-memory execution stores;
  migration 0016 indexes terminal executions by `finished_at`.

### Fixed

- **A panic in an action no longer stops the server or the worker.** Release
  builds used `panic = "abort"`, so the engine's panic boundaries (around
  effects, recovery queries, form sources and node tasks) never ran in
  production: one panicking plugin ended the process and every execution in
  it. Release builds now unwind, and the panic fails its node as in tests.
  Both binaries install a panic hook that counts `nebula_process_panics_total`
  and logs the thread and location; the panic message is withheld because it
  may carry secrets. Binaries are slightly larger (unwind tables).

- **The name of a slot finds only what the slot takes.** A slot that the workflow
  leaves alone gets the resource or the credential with its name. One of another
  type with that name stopped the start, also for an optional slot. It is ignored
  now.

- **An event is not lost while the database does not answer.** A start that could
  not look up the resources and credentials of its workflow counted as refused for
  good. The event is tried again now.

- **Runs that wait do not hold up the others.** A server works on 32 runs at a time,
  and a run that waited kept its place until it was over. So 32 runs with a delay of
  a day stopped every other run for a day. A run gives its place back now while it
  waits, and goes on within a second once its time has come, however many others
  wait. Its limit of time ends it also while it waits for a signal; a run that
  waits for one since before the update gets its limit with its next turn. The runs
  that go on have as many places as `NEBULA_WORKER_CONTROL_BATCH_SIZE` says, apart
  from those of the runs that start.
- **A timer does not repeat finished work.** Two workers could start the same due run
  one after the other, the second from a state that the first had already left
  behind. A worker looks at the version of the run again once it owns it.
- **A command that reaches a run at the end of its turn is not late.** It was taken
  for perhaps carried out and delivered again two and a half minutes later. Now the
  run says that it has not taken it, and the next delivery follows at once.
- **A command outlives a short failure of the database.** If the store failed just
  as a run was to go on, the command counted as refused for good, and the run waited
  for its next one. It is delivered again now.
- **An expression reads the error that a node has now.** With "continue on error",
  a node that failed after it had waited showed its output from before to the
  expressions behind it.

- **A workflow does not store a secret as plain text.** Activation refused a text in
  a secret field of a node or a trigger, but a draft with one was saved, and stayed
  readable in the database and in every answer with the workflow. Creating or
  changing a workflow now answers `422` and names the field
  (`secret.plain_text`). A draft that already holds one can be opened and renamed;
  its next save with nodes has to leave the text out.

- **A field for any JSON takes the whole output of a node.** Activation refused a
  reference to it, and only an expression worked. A field for a text, a number or a
  boolean now takes the whole output of a node that returns just that.

- **An optional resource slot takes only the resource it was given.** A slot that
  the workflow left empty got the resource of another slot of the same kind. It
  is empty now. A slot whose resource is no longer there fails the node instead
  of looking empty, so an action does not go on without it.

- **An active workflow keeps starting after an upgrade.** Until now no start
  worked on a new build until somebody activated the workflow again: a run by
  hand answered 500 "Stored workflow revisions are inconsistent", a webhook an
  empty 500, and an event of a resource stopped the worker. An activation
  belongs to the build that made it. Now the new build compiles the activated
  version again and starts it. Both builds of a rolling upgrade start the
  workflow, and so does the old one after a rollback. A person is asked only
  where something changed for the workflow: a component is gone or no longer
  takes what the workflow gives it, has another major version (before 1.0,
  another minor one), or declares other effects, a new output, a changed
  result, another slot or another way to sign in. Such a start answers 422
  `workflow-incompatible-build` and names the places to check. It works after
  the workflow is activated again, and where the workflow no longer fits, after
  it is changed first. A rollback asks for the same when the older build cannot
  read what the newer one saved. An event of a resource waits about a day for
  the activation. Runs that were already waiting when the build
  changed are not covered by this. In Rust, `WorkflowStartService::new` takes a
  `PlanFlavorRevisionInstaller` after the loader, and
  `CoreFlavorRevisionInputs` has a field `installer`; `nebula-plugin` adds
  `ExecutablePlanRevision::check_successor_of`.

- **The form of an API key no longer asks for a server URL.** The address was
  accepted and then lost: nothing stored or used it. Where a key is sent is set
  in the resource, such as the base URL of `http.api`. A request that still
  sends `server` works as before. In Rust, `ApiKeyProperties` has no `server`.

- **A resource is not reported ready without its credential.** After its
  credential was deleted or revoked, `GET .../resources/{res}/status` went on
  answering `ready`, `healthy: true` and `accepting: true` until a workflow ran
  into it; a resource whose credential needed a new login was `ready` and
  healthy too. Both are now `failed`, within about 40 seconds and without a run.
  The other way round, a resource that a run had found waiting for a new login
  stayed `failed` after the login until the next run; it is `ready` again on its
  own now. `ManagedResourceView::revoked_credential_slot` and
  `ResourceHealthSnapshot::credential_revoked` say so to a host.

- **A pooled resource can hold credentials.** `Pooled` asked its resource to be
  `Clone`, and a `#[credential]` slot is not, so a pool of database connections
  that log in could not be written with `#[derive(Resource)]`. The bound is gone,
  also from sessions, `Manager::warmup_pool` and `Manager::pool_stats`.

- **An OAuth2 login works with answers real providers give.** Only the answer of
  the RFC was accepted, letter by letter, so these failed after the user had
  already agreed at the provider:
  - GitHub, which answers a form unless it is asked for JSON, joins scopes with a
    comma and sends an empty `scope` for a GitHub App;
  - Google, which reports `email` as a URL, and any login where the user unticked
    or the provider added a scope;
  - an answer without `token_type`, as Atlassian documents it.

  A renewal now recognises a dead refresh token also in Atlassian's 403 and in
  GitHub's `bad_refresh_token` with status 200, and asks for a new login. Both
  used to leave the credential blocked until an operator reconciled it. It no
  longer repeats the scopes, because a provider need not accept the names it
  reports.

- **A provider that refuses a token renewal no longer blocks the credential.** One
  answer 429 "too many requests", or any 4xx with a reason Nebula does not know,
  counted as "the outcome is unknown", and the credential stayed unusable until an
  administrator reconciled it. A 4xx says that the request was not fulfilled, so
  the renewal is tried again a minute later, or stops with its reason. The same
  goes for a renewal without a provider whose result could not be stored: it told
  the caller to try again and then refused every attempt.

- **A renewal is sent again after a 5xx or a lost answer.** Such an answer does
  not say whether the provider carried out the renewal, and the credential stayed
  unusable until an administrator reconciled it. Now the same request goes out
  again after 1 minute, then 2, 4, 8 and every 15 minutes, while the stored token
  serves until it expires. The pause is stored with the credential, so it holds
  for every replica and across a restart (migration 0017). If the lost answer had
  replaced the refresh token, the provider refuses the repeat and the credential
  asks for a new login. A refresh command in the pause answers 409
  `credential-refresh-unconfirmed` (`API:CREDENTIAL_REFRESH_UNCONFIRMED`) with
  `Retry-After`. An administrator is still needed where Nebula itself stopped
  during a renewal, where a renewed token could not be stored, and after a revoke
  with an unknown outcome.

- **A refused OAuth2 login says what to change.** A wrong client secret, a
  redirect URI that is not registered or a user who declined all answered 503
  "temporarily unavailable" or "invalid input". Each is now a 422 with its own
  code, such as `oauth.invalid_client`, and a mistake in the token URL, the scopes
  or the client shows before the user is sent to the provider.

- **Ordinary chains of nodes can be activated.** A node with parameters follows
  a node with any output. Activation used to compare the whole output of the
  previous node with the input schema of the next one and refused the edge with
  `PLUGIN_PLAN_GRAPH_V1:SCHEMA_INCOMPATIBLE`, even for two connected
  `core.set_fields`. At run time the parameters are the input of a node, and the
  output it follows is only `$input` for their expressions. The comparison stays
  for a node without parameters, which gets that output as its whole input.
  `validate_workflow_with_resolver` follows the same rule.

- **A condition or a rule can ask whether a secret is given.** It used to see
  every secret as absent, so "a token or a login" refused an input with only a
  token, "not both" let both through, and a field required when a token is set
  was never required. A condition still cannot read the secret. Activation also
  accepts a node whose rule asks for a secret that an expression or a reference
  supplies; the engine checks it before the action runs. An older build refuses
  the plan of such a node.

- **Branches, conditions and nodes that need a list work in an activated
  workflow.** Activation refused all three, although the engine could run them.
  - A connection may leave any main port of its source, such as `true` and
    `false` of `core.if`, a case of `core.switch` and its `default`. Only `out`
    and `error` were accepted (`UNSUPPORTED_SOURCE_PORT`). The ports of a list,
    such as `cases`, are known only while the list and its labels are plain data. An edge
    from `error` is refused when the source also has a case with this name,
    because it would fire for the case and for a failure of the node.
  - `core.map`, `core.filter`, `core.sort`, `core.dedupe`, `core.aggregate` and
    `core.array` take `data` from an expression or a reference, so also from the
    previous node.
    Activation refused it (`INVALID_PARAMETER_CONTRACT`), because it could not
    prove that the value is a list. The engine checks the value before the action
    runs, and a value that is not a list fails the node. What is already known,
    such as missing `operations`, is still refused at activation.
  - A condition or a row of data written as a literal value is accepted. An
    object property that declares no fields takes any key, and an expression at
    any of them; a misspelled key in an object that declares its fields is still
    refused.
    `ValidSchema::first_undeclared_path_outside_open_objects` is this check.
  - A node hands on one value for all its ports: `main_output` of `MultiOutput`,
    or what the `out` port or all of its ports carry. A node after a named port
    that carries something else fails with `ENGINE:OUTPUT_WITHHELD`
    (`OutputWithheld::PortsDiffer`) and does not run on the wrong value. Without
    `main_output` the next node used to run on `null`. The API shows the value
    that was handed on.
  - An input port receives a value only from an edge that fired. When two edges
    joined the same two nodes, both used to deliver as soon as one of them fired.
  - The handler of a wait that timed out runs also when the waiting node had
    given a partial output that cannot be handed on. It used to be refused.

  Before a rollback to a build without this and the previous entry, let the
  running executions of the workflows that need them finish, or terminate them,
  and delete these workflows or turn them off with `POST
  .../workflows/{wf}/deactivate`. The older build refuses their plans as
  `NON_CANONICAL`: a queued start fails, and an unfinished execution waits until
  the newer build is back.

- **Reading a credential no longer fails when it changes at that moment.** A
  rename or a finished refresh between the two reads of a slot projection
  answered `InvalidState`. The row is now read again, up to three times, and
  then the answer is the retryable `Unavailable`.

- **Activation says which value of a node is wrong.** Each
  `PLUGIN_PLAN_GRAPH_V1:INVALID_PARAMETER_CONTRACT` points at the value, such as
  `/nodes/mail/parameters/rows/0/sku`. It used to point at all parameters of the
  node.

- **An expression works in the parameters of an untyped action.** An action that
  takes any JSON passed activation with an expression in its parameters, and the
  node then failed when it ran.

- **A whole number from an expression fills an integer field.** `{{ 10 / 2 }}` is
  `5.0`, and a node with such a field passed validation and then failed to read
  its parameters. The value is now taken as `5`.

- **A failed node says what its resource failed it with.** Its record said only
  `ACTION:FATAL` and "fatal action failure", for a `404` as for a revoked
  credential.
  - The record now carries the error of the managed call, `404 Not Found`, or why
    the stored resource could not be used, and its code in `source_codes`. An
    `OnError` branch and the execution events get the same text.
  - Text that may quote a provider still stays out. A provider's author adds one
    that cannot with `Error::with_detail`. The API also gives it when a kind
    refuses a config that is being saved.
  - A `4xx` or `5xx` in the HTTP adapter of `nebula-sdk` names its status in the
    error's detail: `404 Not Found`, not `Not Found`.
- **A workflow that uses a stored resource can start.** Every such start was
  refused with `WORKFLOW_START:UNSUPPORTED_BINDINGS`: the check dates from before
  the worker could activate a stored resource, and stayed after it could.

- **A stored resource that cannot be used says why.**
  - An action used to get `RESOURCE_NOT_FOUND`, or an empty optional slot, when
    the resource its workflow binds could not be activated. It now gets
    `RESOURCE_UNAVAILABLE` with the reason: a slot without a credential, a
    credential that needs reauthentication, a storage outage.
  - The error is retryable when the reason passes, and a retried node activates
    the resource again. It used to meet the same refusal until the end of the
    turn.
  - Renaming a resource no longer registers it again, which cancelled the calls
    that were using it.
  - A config that its author's `ResourceConfig::validate` refuses is refused when
    it is saved, not when the first workflow needs it.

- **A credential refresh no longer interrupts running work.**
  - Activating a stored resource whose credential was refreshed puts the new
    secret into the running row. It used to register the row again, which
    cancelled the calls of every other run that used it and opened a second set
    of connections.
  - An instance that still uses the old secret is never handed out: the refresh
    hook brings it up to date, or it is replaced. This covers all topologies and
    holds when the hook fails or its event is lost.
  - A refresh made by another worker is picked up when the next call notices it.
    That call waits for it, two seconds at most, instead of failing.
  - A resource whose refresh hook fails or hangs no longer keeps the other
    resources of the same credential out of service.

- **One busy key no longer slows the whole account.** This is about limits per
  key, such as one message per second per chat.
  - The first call of a free key used to wait a whole interval of the key, since
    the account slot and the key slot rarely met: three calls to three free
    chats took three seconds. They now run at once.
  - A chat that was busy, or that the provider paused, used to hold back the
    calls to every other chat of the account.
  - Ten calls refused at the same moment without a `Retry-After` used to count
    as ten refusals in a row and pause the account for minutes. They count as
    one. A `Retry-After: 0` backs off like a missing one instead of being
    repeated at once.
  - A call that waits for a pool connection or a seat while the provider asks to
    slow down now waits out that pause as well.
  - `RateLimitPenalized` is published when a pause starts or moves by more than a
    second, not for every refused call.
- **A stream dropped before its call was made sends nothing.** It used to wait
  for its quota and make the call with nobody left to read the answer.
- **An HTTP answer over its byte budget is recorded as applied.** The provider
  had accepted the request, but the execution journal recorded a rejection. The
  caller still gets a permanent error.

- **Resources keep their limits across a reload or a replacement.**
  - Leases of a replaced `Bounded` row count against its successor, as a pool's
    already did. A license with ten seats could be used twenty times. A custom
    topology opts in through `Topology::inherit_from`; an unbounded row counts
    no leases and passes none on.
  - The queue of a `ResourceHandle` moves to the successor with them, so units
    submitted to the successor wait for the displaced row's leases instead of
    being refused. Units over the cap of a `Bounded::capped` row now queue too,
    up to their deadline.
  - An exclusive resource (`Bounded::exclusive`) never has two sessions open:
    the next one is created after the previous one is destroyed, across a
    reload and a replacement. A custom topology gets the same with
    `Topology::single_instance`.
  - An instance created while the config was being replaced is no longer
    pooled as if it had the new config.
- **A dead backend costs less.**
  - Replaced and removed rows close independently (32 at once, eight instances
    of each), where one hung `destroy` used to hold up every row behind it.
  - A `check` on checkout gets five seconds, and an acquire that spent five
    seconds on rejected idle instances creates a new one instead of trying the
    rest of the pool.
  - Acquires waiting for a resident `create` that fails with a transient or
    exhausted error share that error instead of each repeating it in turn.
  - The refill of a pool's minimum gives a create the pool's own
    `create_timeout`. It used to cut every create after 30 seconds, so a pool
    with slower instances never reached its minimum.
  - An instance whose `reset` or `recycle` panics or hangs is destroyed. It used
    to be dropped without `destroy`, which left the session open.
  - Maintenance probes every idle instance of a LIFO pool. It used to probe the
    most recently used one again and again.
- **Resource metrics count refusals.** An acquire that found its row but was
  refused before the checkout (suspension, phase, recovery gate, rate limit)
  counts in `nebula_resource_acquire_error_total`, and `Manager::acquire_any`
  reports a full topology like every other acquire. A unit that found its row
  full until the deadline publishes `BackpressureDetected`, and the acquire
  wait includes the time spent in the row's queue. A retired row counts once as
  destroyed.

- **A node receives the file that the node before it returned.** The engine
  handed on only `ActionOutput::Value`: after a `Binary`, `Collection`,
  `Reference` or `Deferred` output the next node ran on `null` and the execution
  succeeded. A `Binary` now arrives as a `File` and a `Collection` as an array.
  The engine cannot read external storage, wait for a deferred result or carry
  more than 512 KiB in a value; a node that reads such an output fails with
  `EngineError::OutputWithheld` (`ENGINE:OUTPUT_WITHHELD`) and the reason. A node
  that does not read it runs as before.

- `GET /actions` and `GET /actions/{key}` answered 503 on `nebula-server`: the
  action catalog was never filled. It now lists the linked release's actions.

- **An unregistered resource is no longer reported as a missing
  credential.** `nebula_resource::Error::to_core_error` projected
  `ErrorKind::NotFound` ("resource key not in registry") onto
  `CoreError::CredentialNotFound`, so an action asking for a resource nobody
  registered failed with `CORE:CREDENTIAL_NOT_FOUND` and the resource key in
  the credential field — pointing the operator at the wrong binding. It is now
  `CoreError::ResourceNotFound` (new variant and `resource_not_found`
  constructor, code `CORE:RESOURCE_NOT_FOUND`, category `NotFound`, never
  retryable), and the inverse `From<CoreError>` maps it back to `NotFound`
  with its key. In that inverse, `CoreError::CredentialNotFound` now becomes
  `ErrorKind::Permanent` instead of `NotFound`: an optional resource lookup
  reads `NotFound` as "absent", which would have hidden a missing credential.
  Code matching `CoreError::CredentialNotFound` on a resource accessor's
  result must match `ResourceNotFound`.

- **One resource's slow teardown no longer holds another resource's
  capacity.** A manager's resources share one `ReleaseQueue`, whose workers
  awaited each release to its end and were fed round-robin, each from its own
  channel. A release carries its pool permit until it settles, so one `destroy`
  waiting 20 s on a dead backend kept an unrelated healthy pool's permit queued
  behind it for those 20 s (every acquire answered `Backpressure`), even with
  the other worker idle. The workers of a lane now take from one shared channel
  and each runs up to 64 jobs at once: a hung teardown holds a slot until its
  own deadline and the jobs behind it still run. The bound stays — once every
  slot of a lane is held, later jobs wait in the channel, then the fallback and
  rescue windows, as before. `Provider::destroy` and `on_release` hooks of one
  resource can therefore overlap more than `release_queue_workers` times; they
  were already concurrent at two.

- **`ManagerConfig::with_release_queue_workers(0)` no longer panics.**
  `Manager::with_config` aborted the host on a zero from configuration; the
  count is now raised to one, as is `ReleaseQueue::new(0)`.

- **A panicking limit store no longer leaks rate-limit refund slots.**
  `ResourceLimiter` bounds its background refunds with a counter that was
  decremented after the refund call; a `LimitStore::cancel` that panicked
  skipped the decrement, and enough of them stopped every later refund. The
  slot is now returned by a drop guard however the refund task ends.

- **Concurrent acquires of one resident resource no longer queue behind each
  other.** Every acquire of a live resident master took two fair async locks
  for a few hundred nanoseconds of reads: the topology's state lock, held
  exclusively, and the framework idle queue's lock, although a non-pooling
  topology's queue is always empty. A fair lock hands itself from waiter to
  waiter, so once two acquires met, every following one parked behind the
  previous. On four threads sharing one resident row an acquire went from 6 µs
  to 68 µs and the row topped out at 60 000 acquires per second. `Resident`
  now holds its state shared on the hit path and exclusively to build, rotate
  or close, and `InstanceStore::checkout` answers an empty queue from a length
  published at the end of every hold of the lock. The same four threads now
  take 9–10 µs per acquire, about 400 000 per second; a pool's idle miss skips
  the lock the same way. A rotation hook, a build or a close in progress still
  holds back every acquire of the row.

- **HTTP replay defaults to PostgreSQL in a PostgreSQL deployment.** With
  `API_IDEMPOTENCY_BACKEND` unset, `ApiConfig::from_env` chose `memory` even
  under `API_EXECUTION_BACKEND=postgres`, so each replica kept its own
  `Idempotency-Key` records and a retry routed to another replica executed
  again. An unset backend now follows the execution backend
  (`IdempotencyBackend::default_for`): `postgres` with a PostgreSQL execution
  backend in a build with the `postgres` feature, `memory` otherwise. An
  explicit `API_IDEMPOTENCY_BACKEND=memory` still wins, and an explicit
  `postgres` without a PostgreSQL execution backend still fails at startup.

- **A cancel no longer waits on a dead worker's parked execution.** A `Cancel`
  drained while another worker held the execution's lease was recorded for
  that holder and acknowledged. When the holder died first, nothing applied
  it until the execution's own timer fired (up to 24 hours for `core.delay`),
  or ever for a signal wait without a timeout. `ExecutionStore::request_cancel`
  now also makes a live execution due for `list_due_timers` at the request's
  instant, and commits keep it due until the execution is terminal, on
  SQLite, PostgreSQL and the in-memory adapter. The durable-timer sweep
  cancels such an execution once its lease is free. No migration is needed.

- **A cancel that arrives while a run starts or stops to wait takes effect.**
  A worker acknowledged a `Cancel` as soon as it found the run in its own
  process, and that was not always enough:
  - A run that was just starting noticed the cancel only at the next lease
    heartbeat, up to 10 seconds later.
  - A run that was just stopping to wait for a signal lost it: the execution
    stayed `Paused`, without a timer that would ever wake it. When the cancel
    came right after the waiting node was stored, the node was cancelled and
    the execution still read `Paused`, so not even the signal could end it.

  The request is now always recorded on the execution row before the worker
  looks for the run, and a run looks for it when it becomes visible to the
  worker and again after it has released its lease. A `Cancel` that could not
  be recorded stays in the queue. Because it is recorded, a cancel is also
  applied when the worker stops right after it acknowledged the command.

- **Metric label sets no longer grow without bound.** Every distinct label set
  used to create a new series that lived until `retain_recent`, and nothing
  stopped an id or URL from becoming a label. `MetricsRegistry` now enforces
  `CardinalityLimits` on series creation: it strips identifier and URL keys
  (`HIGH_CARDINALITY_LABEL_KEYS`, such as `execution_id` and `url`) and caps
  each metric at 1 000 label sets. Past the cap, new label sets fold into one
  overflow series whose label values are all `__overflow__`, so the
  observations are still recorded; each folded label set increments
  `nebula_metrics_series_overflow_total{metric}` and the first one logs a
  warning. `MetricsRegistry::with_cardinality_limits` changes the cap or the
  denied keys. No in-tree metric uses a denied key or comes near the cap.

- **The `simple_action!` docs point to an example that exists.** They named
  `examples/hello_action.rs`, which was never there. The new
  `sdk_hello_action` example (`cargo run -p nebula-examples --example
  sdk_hello_action`) is the first example that uses `nebula-sdk` alone, so
  building the examples now also compile-checks the integration-author path.

- **`#[credential]` synthesizes a refresh strategy the scheme family allows.**
  Without a hand-written `fn policy`, a credential with `fn refresh` always got
  `RefreshStrategy::RefreshToken`, so one whose `AuthScheme::Family` declares
  only `ReAcquire` or `ReMintLocal` failed every `resolve_with_refresh` with an
  F3 containment violation. The synthesized policy now takes the family's
  declared class: `RefreshToken` if offered, else `ReMintLocal`, else a silent
  `ReAcquire`. State-dependent strategies still need a hand-written `fn policy`.

- **Registered webhooks survive restarts and route on every replica.**
  The server never attached the webhook provider registry or context factory,
  so webhook registration answered 503, and the routing table only held
  activations minted by the process itself: storage bootstrap validated rows
  but routed none. The `all` and `webhook` transports now attach both, the
  routing key is the token hash `webhook_activations` stores, and the server
  routes every active row before serving and every 30 seconds after.
  Registered and restored handlers are started before their URL answers, so
  signed deliveries no longer fail with 500. A route whose row is no longer
  active answers 404 and is dropped at the next sync.
  `nebula-api` adds `sync_webhook_routes`, `spawn_webhook_route_sync`,
  `RecordWebhookContextFactory`, `default_webhook_providers` and
  `AppState::with_webhook_providers`; `bootstrap_webhook_activations` takes
  the transport to route on, and `WebhookActivationContextFactory::build`
  returns a `Result`.

- **Node results live in the deployment database.**
  The server and worker composition roots wired an in-memory `NodeResultStore`
  (with a startup warning) even on SQLite and PostgreSQL, so node outputs, typed
  results and workflow inputs were lost on restart and not shared between
  replicas. They now use `SqliteNodeResultStore` / `PgNodeResultStore` on the
  admitted deployment pool. Migration `0013_node_results.sql` adds
  `node_outputs`, `node_results` and `workflow_inputs`, children of their
  execution that cascade with it; it only creates empty tables. A durable save
  for an execution the database does not hold is `NotFound`, and the bulk loads
  answer in node-id byte order on every backend.

### Security

- **Dependencies patched for new RustSec advisories.** `zstd` 0.14 with
  `zstd-safe` 8.2 and `zstd-sys` 2.1.2 (through `async-compression` 0.4.51 and
  `compression-codecs` 0.4.46, used by `tower-http` response compression) fix
  RUSTSEC-2026-0403 and RUSTSEC-2026-0410; `tokio` 1.54.1 fixes
  RUSTSEC-2026-0386, `ctutils` 0.4.6 fixes RUSTSEC-2026-0385, and the yanked
  `clipboard-win` 5.4.1 moves to 5.4.3. RUSTSEC-2026-0387 (`crypto-bigint`
  0.5, reached only through `jsonwebtoken`'s ECDSA code) is ignored in
  `deny.toml`, like the existing RSA advisory: the API verifies HS256 only.

- **Expressions have a wall-clock budget.** The step budget only counts work
  the evaluator can see, so an expression that compiled a distinct regex per
  loop iteration stayed inside it and held a blocking thread for minutes.
  The evaluator now also checks a per-call time budget (default one second)
  while it charges steps and before each regex match, and stops with
  `ExpressionError::TimeLimitExceeded`. `EvaluationPolicy::with_max_eval_duration`
  sets it; a context can only tighten the engine's budget. Node input
  resolution reports it as validation code `expression.time_limit` and the
  error "input expression exceeded its evaluation time budget".

- **Credential ciphertext is bound to its owner.** The encryption layer used
  the credential ID alone as AAD, so ciphertext copied into a row with the same
  ID under another owner decrypted there. New and rewritten material now binds
  a domain tag, the owner partition and the credential ID (envelope field
  `aad: 2`). Rows sealed before this change still decrypt with the ID-only AAD
  and are re-sealed with the owner bound at their next material write.

- **The credential resolver's handle cache is bounded.** Every resolved
  handle, with its decrypted scheme material, stayed in
  `CredentialResolver`'s cache for the life of the process, including
  handles for deleted, revoked or unused credentials. A handle not resolved
  for 15 minutes is now dropped, the cache holds at most 10,000 handles
  (least recently used goes first), and delete, revoke, or a resolve that
  finds the row gone drops that credential's handles at once. A handle
  evicted while a caller still holds it is no longer updated in place by
  later refreshes; resolving again returns a current one.

### Changed

- **Locks in nebula-resource, the engine, metrics and plugin-postgres use
  `parking_lot`.** About 170 `std::sync::Mutex` call sites recovered from
  poisoning with `unwrap_or_else(PoisonError::into_inner)`; `parking_lot`
  locks do not poison, so the recovery code is gone and the behaviour is the
  same. Locks paired with a `std::sync::Condvar` in tests stay on `std`.

- **New dependency versions wait 7 days.** `.cargo/config.toml` sets
  `registry.global-min-publish-age = "7 days"` (stable since Cargo 1.101), so
  `cargo add` and `cargo update` skip versions published in the last week;
  Dependabot gets the same `cooldown`. A hijacked release is usually yanked
  within that window. Pin an urgent fix with `cargo update -p <crate> --precise`.

- **Rust 1.101 is the toolchain and the MSRV.** `rust-toolchain.toml`,
  `rust-version`, clippy's `msrv` and every CI pin move from 1.100 to 1.101.
  Release builds set `trim-paths = "object"`, so binaries and panic messages
  no longer carry the build machine's paths (the `profiling` profile keeps
  them). `InFlight` holds its release hook in `std::sync::SyncView` instead of
  a `Mutex`. `PortKey`, `BranchKey`, `MetadataName` and
  `DestinationCapability` implement `FromStr` (so `"out".parse()` works);
  `TryFrom<&str>` stays and delegates to it. Bracket and marker stripping
  uses `str::strip_circumfix` (1.98). Module docs (`//!`) now resolve
  intra-doc links in their own module, as rustdoc 1.101 does.

- **Rust 1.100 is the toolchain and the MSRV.** `rust-toolchain.toml`,
  `rust-version`, clippy's `msrv` and every CI pin move from 1.97 to 1.100.
  Code adopts what 1.98–1.100 stabilised: `std::mem::DropGuard` replaces the
  `scopeguard` crate, `Atomic::try_update` replaces the deprecated
  `fetch_update`, and `bool::ok_or(_else)`, `Option::map_or_default`,
  `str::trim_prefix`/`trim_suffix`, `Vec::from_fn`,
  `String::from_utf8_lossy_owned` and `bool::toggle` replace hand-rolled
  equivalents. `ShutdownError::ResourceTeardownFailed::source` and
  `PlanFlavorRevisionBridgeError::StoredPairMismatch` fields are boxed.

- **Dependencies move to their current majors.** Among them opentelemetry
  0.33, sentry 0.49 (the combined tracing layer becomes span, breadcrumb and
  error layers with the same level routing; an out-of-range
  `SENTRY_TRACES_SAMPLE_RATE` now falls back to 0.1 instead of panicking),
  jsonwebtoken 12, totp-rs 6, utoipa 6, jsonschema 0.67, aes-gcm 0.11, argon2
  0.6 (hashes from 0.5 still verify), quick-xml 0.43, parking_lot 0.13, ulid 3
  and eframe 0.38. `nebula-client`'s UI-only dependencies are now behind its
  `ui` feature.

- **A cluster rate-limit slot costs one PostgreSQL round trip.**
  `PgLimitStore::reserve` used a four-step transaction (`BEGIN`, a locking
  upsert, an `UPDATE`, `COMMIT`) for every rate-limited provider attempt. A
  reservation on an existing key is now one statement that locks the row,
  reads the server clock after the lock, runs the same GCRA steps in SQL and
  writes the result. A key's first reservation and reservations with a
  `ReservationId` keep the transaction. Decisions are unchanged: the store
  still passes the `LimitStore` conformance kit, and a new differential test
  checks the statement against the Rust `step` functions.

- **`nebula-expression` no longer depends on `nebula-log`.** It used that
  crate only for two re-exported `tracing` macros, which pulled the subscriber
  stack (`tracing-subscriber`, `tokio`) into every expression consumer. It now
  calls `tracing` directly; its events are unchanged. No workspace crate
  depends on `nebula-log` any more.

- **CI uses about half as many jobs.** The test matrix runs three balanced
  shards instead of one job per crate (`cargo xtask ci-plan --shards`), each
  still testing every crate on its own; quick checks share one job, no check in
  `ci.yml` waits for another one, and dependency builds are cached again under
  Cargo 1.100. Caches exist only for jobs that run on pull requests and are
  compressed harder, so that together they fit into GitHub's 10 GB. A push no
  longer waits for the last job of the run it replaced. The required checks stay
  `CI` and `Tests`.

- **SQLite execution reads no longer wait for writes.** A file-backed SQLite
  deployment in WAL mode now opens four read-only connections beside its one
  writer (`sqlite::DeploymentPool::read_pool`). The server serves execution
  reads (`get`, cancel checks, the due-timer scan, history and counts) and the
  execution journal from them, so they no longer queue behind writes on the
  single connection. Every write, and every other store's reads, stay on the
  writer; in-memory databases keep one connection. `SqliteExecutionStore`
  gains `with_read_pool`, and `DeploymentPool` gains `close`, which closes both
  pools. The storage README now describes the SQLite deployment class.

## [0.33.0] - 2026-10-07

This is the first versioned section. Workspace versions before 0.33.0 were
never tagged, so every change up to 0.33.0 is collected here.

### Breaking

- **Workspace version advances to 0.33.0.** This minor release records the
  breaking execution-history and inspection API changes: consumers must replace
  `RunningExecutionSummary` and `ExecutionOutputsResponse`, and migrate
  `ListExecutionsResponse` from offset pagination to the cursor-based contract.
  All workspace packages and external SDK fixture pins move in lockstep.

- **Ordinary serving consumes accepted executions.** The server now owns an
  in-process worker by default, using its admitted deployment pool, linked release
  and credential projection. Startup acknowledges installed worker loops before
  serving; mandatory worker failure stops HTTP. SQLite is the deployment default;
  selecting Memory is rejected. `--execution separate-workers` requires PostgreSQL.
  This does not supply a desktop launcher or eliminate key, artifact identity
  and initial-owner setup requirements.

- **Identity follows the deployment database.** `API_AUTH_BACKEND`,
  `AuthBackendKind` and `AuthApiConfig.backend` are removed. The server derives
  identity persistence from the admitted `API_EXECUTION_BACKEND` database and
  reuses its pool, so offline owner setup and ordinary login share the same
  SQLite or PostgreSQL identity state. Remove `API_AUTH_BACKEND` from existing
  configuration; its presence is rejected with a value-free diagnostic rather
  than ignored or treated as an alias. OAuth configuration remains independent
  of storage selection.

- **Worker command admission.** Unknown worker arguments now fail with usage
  and exit code 2 instead of being ignored. Both deployment binaries support
  `--help` and `--version` before loading configuration or initializing telemetry
  and storage.
  Invalid credential keys also fail before either process opens its database;
  server artifact identity, bind override and tenant bootstrap configuration
  are admitted before storage setup. Server startup errors use readable cause
  messages instead of Rust debug output.

- **Persisted execution inspection.** Execution GET detail now returns typed
  lifecycle status, RFC3339 timestamps (no synthetic start time), snapshot
  revision, node states, attempts, safe failure records and recorded outputs.
  Corrupt snapshots fail rather than returning invented defaults. Command
  acknowledgements retain their existing response shape. The unused cache-based
  outputs handler and its transport DTO are removed; node data comes from the
  committed snapshot. External output metadata never exposes backend blob keys.
  Attempts are one-based; `recorded_at` denotes record creation, not dispatch
  timing. Current output preserves reference/binary/collection kinds and refers
  to the primary output; named output ports are not included yet.

- **Checkpointable inline binary data.** `BinaryStorage::Inline { bytes }`
  replaces the tuple variant, which could not serialize under its tagged enum.
  Stored binary references retain their existing representation.

- **One typed resource acquisition interface.** Host-side callers use
  `Manager::acquire::<R>` or `acquire_for_identity::<R>`; `Provider::Topology`
  selects the lifecycle policy. The six pooled/resident/bounded acquisition
  aliases are removed. Action code continues to submit units through
  `ResourceHandle`; its interface and lifecycle behavior are unchanged.

- **Eight-aggregate database baseline.** The development migration history is
  replaced by paired `0001_identity.sql` through `0008_platform.sql` catalogs.
  This supersedes the transition migration numbers recorded below. Databases
  created with the old catalog are rejected; recreate disposable development
  databases with `task db:reset`. Future schema changes append immutable paired
  migrations. Credential reconciliation, retry gates and live revision records
  now reject incomplete NULL shapes at the database boundary.

- **Resources on the database standard (migration 0071).** `port_resources`,
  the resource runtime status tables and the shared-resource runtime tables are
  replaced by `resources`, `resource_status_snapshots`,
  `resource_status_heartbeats`, `shared_resources`, `resource_subscriptions`,
  `resource_source_leases`, `resource_events`, `resource_deliveries` and
  `resource_execution_handoffs`; existing rows are dropped. Stored and shared
  resources belong to their workspace (`ON DELETE CASCADE`): creating a stored
  resource or resolving a shared resource in a missing or archived workspace is
  `NotFound`. Publishing status for a missing or archived stored resource is
  `NotFound`, and an archived resource reports no live status. Instants are
  microsecond `TIMESTAMPTZ` / INTEGER columns and fencing generations
  non-negative integers (a generation past `i64::MAX` is exhausted). Reset
  local databases.

- **Credentials live in the deployment database (migration 0070).** The
  credential store, refresh claims, refresh incidents (renamed
  `credential_refresh_incidents`) and pending interactions move onto the
  database standard and into the tenancy/execution database, with a
  `(org_id, workspace_id)` foreign key to `workspaces` (`ON DELETE CASCADE`).
  Creating a credential or a pending interaction requires a live workspace
  (otherwise `NotFound`); archived credentials are unusable, and adjudicating
  one is refused with `RefreshClaimAdjudicationError::AggregateUnavailable`.
  `NEBULA_CRED_DB`, its `nebula-credentials.db` default and
  `NEBULA_CRED_DB_MAX_CONNECTIONS` are removed with no fallback: server and
  worker open credentials on the execution backend's own deployment pool
  (`API_EXECUTION_BACKEND` / `DATABASE_URL`) — no second pool on the same
  database. Storage API: `SqliteCredentialPersistence::connect_pool` and
  `PgCredentialPersistence::connect_pool` take that pool;
  `PgCredentialPersistence::connect_sized` / `connect_with_sized` and
  `DEFAULT_CREDENTIAL_POOL_SIZE` are removed; `sqlite::open_memory_deployment`
  opens the in-memory deployment database. Reset local databases.

- **Journaled agent turns and recorded reads (experimental); development
  packages advance to 0.32.0 in lockstep.** A default-contract
  (`Journaled`) agent action on a durable turn now runs under its node's
  effect journal, one positional run per turn (`turn{n}/unit/v1/#{k:06}`):
  its writes execute and are recorded in the operation ledger **instead of
  being refused `NotSent`**, and its turn state is checkpointed after every
  turn that returned `Continue` (the iteration checkpoint store, unchanged).
  Model calls are ordinary resource operations declared with the new
  `Effect::RecordedRead`: their answer is recorded before the agent sees it
  and replayed on recovery without a provider call (invariants S10, S11).
  Agents stay out of the stable SDK and API (canon §6.2).
  - `nebula-resource`: `Effect::RecordedRead` (`as_str` `recorded_read`,
    replay safe) and `Recovery::Observation` (both on `#[non_exhaustive]`
    enums). `RecordedRead` is only for calls with **no provider-side
    effect** (hosted tools, stored responses, server-side conversation
    appends and uploads are `Idempotent` or `Write`). Under a journal its
    answer is recorded before return (≤ 1 MiB less 1 KiB, never
    digest-only), an unrecorded answer is withheld (`Transient` /
    `MaybeSent`), and a spent ceiling fails `Exhausted` — never
    `OutcomeUnknown`; `RECORD_OUTPUT = false` with it fails the build and is
    refused at submit; a streamed one is refused under a journal; without
    a journal it runs as a plain read.
  - `nebula-storage-port`: `EffectSlotBinding::observation` (a new public
    field: struct literals must set it, `false` for an effect);
    `OperationProtocolRecord::is_observation` and
    `admits_unsent_failure`; `RecordUnsentFailure` is also admitted on an
    observation slot after a crossing. The record carries an optional
    `observation: true` field — absent for effects, so their records stay
    byte-identical; no SQL migration. **Rollback hazard**: the record is
    `deny_unknown_fields`, so a build from before 0.32.0 refuses to decode
    an observation's record.
  - `nebula-plugin`: agent nodes compile into Graph-v1 plans (kind
    `agent`) under the new plan epoch **compiler 7** / hash 3, the first
    whose action kind grammar includes `Agent`; the
    `UNSUPPORTED_NODE_KIND` expected value is
    `stateless|stateful|control|agent`. Every new plan is recorded at
    epoch 7, so **plan revision ids change** for newly compiled plans
    (the same workflow compiled by 0.31 and 0.32 gets different ids).
    Epoch 5 and 6 records decode exactly as before; an `Agent` kind under
    them, or a capability-gated agent under any epoch, is non-canonical
    even with a valid seal. **Rollback hazard**: a build from before
    0.32.0 refuses every epoch-7 plan by its `RecordedPlanEpochV1` header
    (`UnsupportedFormat`), not only those holding an agent node.
  - `nebula-action`: metadata admission refuses an agent declared with
    `IsolationLevel::CapabilityGated` (new
    `ActionPackageValidationError::CapabilityGatedAgent`, on a
    `#[non_exhaustive]` enum): the runtime never runs one, so it fails
    when its factory is built instead of at every dispatch.
  - `nebula-engine`: `RuntimeError::AgentTurnCapExceeded`
    (`RUNTIME:AGENT_TURN_CAP_EXCEEDED`): a `max_turns()` above 10 000 is
    refused before turn 0, never clamped. A turn past its timeout stays
    retryable and its retry replays the turn. New counter
    `nebula_effect_journal_recorded_read_bytes_total` and the
    `observation` phase of `nebula_effect_journal_prepares_total`.
  - Model answers are kept as plaintext JSON evidence with their execution
    and may contain user data (see the storage durability matrix); prompts
    are digested, never stored.
  - Migration:

    | Before (≤ 0.31) | 0.32.0 |
    |---|---|
    | a model / retrieval operation declared `Effect::Read` whose answer steers a later effect | `Effect::RecordedRead` (keep `RECORD_OUTPUT` true; only with no provider-side effect) |
    | a `Journaled` agent relying on its writes being refused | declare the agent `#[action(read_only)]`, or make its writes journal-safe (determinism contract in `nebula_action::agent`) |
    | `EffectSlotBinding { .., concurrent_with }` | `EffectSlotBinding { .., concurrent_with, observation: false }` |
    | an agent with `max_turns()` above 10 000 | at most 10 000 |
    | an agent with `IsolationLevel::CapabilityGated` | `IsolationLevel::None` (the runtime never ran a gated agent) |

- **`CheckpointStore` becomes the fenced, version-bound store of journaled
  stateful actions' iteration checkpoints; development packages advance to
  0.31.0 in lockstep.** A journaled stateful node now resumes at its last
  iteration checkpoint instead of replaying every iteration: after each
  `Continue` whose effect barrier passed, the engine saves the next
  iteration, the state (canonical JSON, ≤ 1 MiB) and its SHA-256, the delay
  and the attested ledger-position count under the execution lease; a resume
  verifies the digest and the count against the operation ledger and halts
  (`ENGINE:EFFECT_ITERATION_CHECKPOINT`) on any contradiction, or defers when
  the store does not answer. Attested iterations never run again (invariant
  S9); a divergence inside them is no longer detected — the accepted
  narrowing. Paired migration `0062_port_iteration_checkpoints` is
  aggregate-neutral (the catalog floor stays at 0040).
  - `nebula-storage-port`: `CheckpointStore::{save,load}_stateful_checkpoint`
    are replaced by `load_iteration_checkpoint(&IterationCheckpointKey)` and
    `save_iteration_checkpoint(&IterationCheckpointKey, &IterationCheckpoint,
    FencingToken) -> CheckpointSaved`; new `IterationCheckpoint`,
    `IterationCheckpointKey`, `IterationCheckpointError`, `CheckpointSaved`
    and the `MAX_*` bounds.
  - `nebula-storage`: `InMemoryCheckpointStore::new` takes the
    `&InMemoryExecutionStore` whose leases fence it; new
    `SqliteCheckpointStore` and `PgCheckpointStore`. The worker and server
    composition roots use the SQL adapters (checkpoints are no longer
    in-memory on SQLite/PostgreSQL deployments).
  - `nebula-tenancy`: `ScopedCheckpointStore` re-addresses the key under its
    bound scope and passes the fence through.
  - `nebula-engine`: `EffectExecutionError::IterationCheckpoint`; the
    `ExecutionStores.checkpoints` field is now read. New counters
    `nebula_effect_journal_checkpoints_total{outcome}` and
    `nebula_effect_journal_resumes_total{outcome}`, and the
    `iteration_checkpoint` verdict code.
  - Migration:

    | Before (≤ 0.30) | 0.31.0 |
    |---|---|
    | `InMemoryCheckpointStore::new()` | `InMemoryCheckpointStore::new(&execution_store)` (the in-memory execution store the other in-memory ports share) |
    | `ExecutionStores { checkpoints: Arc::new(InMemoryCheckpointStore::new()), .. }` on a SQLite / PostgreSQL deployment | `SqliteCheckpointStore::new(pool)` / `PgCheckpointStore::new(pool)` over the execution store's pool |
    | `store.save_stateful_checkpoint(&scope, exec, node, json)` | `store.save_iteration_checkpoint(&IterationCheckpointKey::new(&scope, exec, node, action_key, version)?, &IterationCheckpoint::new(..)?, fencing)` |
    | `store.load_stateful_checkpoint(&scope, exec, node)` | `store.load_iteration_checkpoint(&key)` |
    | journaled stateful node replays from iteration 0 on every attempt | resumes at its last verified checkpoint; replays from 0 only without one |

- **`nebula-resource` removes the `Lease` managed-call facade; development
  packages advance to 0.30.0 in lockstep.** `call::ResourceHandle<R>`
  (`Manager::handle`, `handle_for_identity` and the erased `handle_any*`
  family) is the only managed call facade: every attempt checks out an
  instance of its own after its quota and row-gate waits, so no unit holds a
  connection while it waits. Holding one instance across several units
  belongs to a future, qualified explicit-session profile, not to an
  unbounded escape hatch.
  - Removed: `call::Lease<R>` (and its root re-export `nebula_resource::Lease`),
    `ResourceGuard::into_lease`, `impl From<ResourceGuard<R>> for Lease<R>`,
    `Lease::submit` / `submit_streaming` / `closing` / `is_closing` /
    `resource_key`, and the per-lease unit caps (one unit at a time on a
    `Pooled` / `Bounded` lease, 64 on a shared one) — a handle's units queue
    at the row gate, sized to the topology's capacity, instead.
  - `ResourceGuard` and `Manager::acquire*` stay as host-only capabilities of
    the manager, the engine and tests; a guard no longer becomes a facade.
    `OperationCx::closing` is the closing notice of the row generation the
    unit started under.
  - `nebula-sdk` is unaffected: it stopped exporting `Lease` in 0.27.0.
  - Migration:

    | Before (≤ 0.29) | 0.30.0 |
    |---|---|
    | `manager.acquire::<R>(&ctx, &opts).await?.into_lease()` (or `Lease::from(guard)`) | `manager.handle::<R>(&ctx)?` (`handle_for_identity` for a pinned slot identity) |
    | `lease.submit(op)` / `lease.submit_streaming(op, n)` | `handle.submit(op)` / `handle.submit_streaming(op, n)` |
    | `lease.closing()` / `lease.is_closing()` | `OperationCx::closing()` inside the operation; the row's suspension or removal shows as the unit's refusal |
    | several units sharing one held instance | one unit per attempt, or a `ResourceHandle::session` on a pooled `SessionProvider` for several native calls on one connection |

- **`nebula-storage-port`: `EffectSlotBinding` gains `concurrent_with:
  Option<&[PositionRange]>`; development packages advance to 0.29.0 in
  lockstep.** The lower positions of an occurrence's run whose unit was
  still open when it was first prepared — the exact set, never truncated,
  as canonical runs (`PositionRange`: `first..=last`, persisted
  `[first, last]`; ascending, disjoint, not adjacent; `coalesce` builds them
  from ascending positions, `any_contains` tests one), at most
  `OperationProtocolRecord::MAX_CONCURRENT_RANGES` (64) runs — are
  persisted with the first preparation inside the protocol record
  (`OperationProtocolRecord::concurrent_with() -> Option<&[PositionRange]>`,
  builder `concurrent_with`; a non-canonical list or one of more runs is an
  invalid record), never part of the natural key or the prepare identity.
  The engine refuses a fresh effect whose open lower units would need more
  runs, unsent: `JournalRefusal::ConcurrencyLimit` (`concurrency_limit`,
  `Permanent` / `NotSent`, "too many interleaved concurrent effects") and
  the verdict `EffectExecutionError::JournalConcurrencyLimit`
  (`ENGINE:EFFECT_JOURNAL_CONCURRENCY_LIMIT`; metric labels
  `refusal="concurrency_limit"` and `code="concurrency_limit"`). `Some([])`
  ("nothing ran concurrently") is persisted as an explicit `[]`; `None`
  ("unknown": an owner that records no concurrency, or a record written
  before the field existed) leaves it out. No schema migration: the
  protocol is a JSON payload, and records written without the field read
  back unchanged (`None`). A struct literal must name the field (`None` for
  a binding without positional runs). The engine's effect journal records
  it for every fresh slot and uses it to replay
  concurrent units after a crash instead of halting;
  `nebula_resource::call::journal::EffectJournal` gains a defaulted
  `finish_occurrence(&str)`, called by the unit runtime when a unit
  settles (whether or not its caller keeps the handle), and when its owned
  state is dropped as a fallback — once.
- **Unsent failures are recorded, and a superseded effect replays them.**
  `nebula-storage-port`: `OperationCommand::RecordUnsentFailure { failure:
  UnsentFailureCode }` (new; `UnsentFailureCode` is an owner's secret-free
  token, 1 to 64 bytes of `[a-z0-9_@.]`) keeps how a slot's unit failed
  while sending nothing, in the protocol record
  (`OperationProtocolRecord::unsent_failure()`, builder `unsent_failure`;
  absent unless recorded, so older records read back unchanged). Permitted
  only while the slot is `Prepared` or `BeforeBoundary` (`ProtocolConflict`
  otherwise); a later classification replaces it and any later call or
  outcome clears it; a record carrying one in another phase is invalid.
  All adapters share the transition (in-memory, SQLite, Postgres; no
  migration). `nebula-resource`: `JournalRefusal::Superseded` now carries
  `Option<UnsentFailure>`; `UnsentFailure` (new: an `ErrorKind` with its
  payload — `of`, `kind`, `code`, `parse`), `ErrorKindCode::parse`, and a
  defaulted `EffectJournal::record_unsent_failure(slot, failure)` the unit
  runtime awaits when a prepared unit settles failing with nothing
  crossed, before the failure reaches the program. A superseded effect
  then fails with the recorded kind (e.g. `Exhausted { retry_after }` for a
  throttle) instead of `Permanent`, so a program that branched on it
  replays the same branch; a slot written before classifications existed
  still fails `Permanent`. The engine fails closed when the record does
  not land: the position turns uncertain (no fresh effect above it is
  prepared in that attempt) and the node defers, so a retry meets the slot
  again and records it.
- **A replay keeps the recorded order of calls, and a gated run observes
  cancellation while its handle is built.** Before granting a call, the
  engine's effect journal now waits until every lower unit of the slot's
  run open in the attempt that the slot's recorded `concurrent_with` does
  not name has settled, so two recorded slots that both sent nothing are
  not applied in reverse when a replay polls them together (listed units
  stay concurrent; a slot without a list waits on nothing; a wait past the
  unit's budget refuses the grant deferring, nothing sent). A stateful run
  under an iteration barrier races the factory's handle build against
  cancellation and closes admission at once, so work the build detached
  cannot turn the cancellation into a barrier failure. No API change.

- **A stable resource configuration fingerprint advances development packages
  to 0.28.0 in lockstep.** `ResourceConfig::fingerprint` is durable: the effect
  journal binds every recorded effect's destination to it, yet the derive and
  the SDK `HttpConfig` computed it with `std::hash::Hash` folded into
  `DefaultHasher`, whose output is stable neither between compiler versions
  nor across platforms — after a toolchain update every in-flight journaled
  slot would have failed as a contract mismatch. The trait signature is
  unchanged (`-> u64`); its contract and the derive change:
  - `nebula-resource`: new `ConfigFingerprint` builder and
    `ConfigFingerprintError` (also exported from
    `nebula_sdk::integration::resource`). The fingerprint is the first eight
    bytes, big-endian, of `SHA-256("nebula-resource/config-fingerprint/v1" ||
    0x00 || canonical JSON)`, where the canonical JSON is an object of the
    fingerprinted fields keyed by name, each written by its `Serialize` impl
    with every object's keys sorted (a duplicate key refused, 1 MiB per
    field). Declaration order and map iteration order do not change it; a
    field rename does. The trait docs now require a pure function of the
    configuration's content and forbid `Hash`/`DefaultHasher`.
  - `#[derive(ResourceConfig)]`: every fingerprinted field must implement
    `serde::Serialize` instead of `std::hash::Hash` (skip a field with
    `#[config(skip_fingerprint)]`). The derive now always emits `validate`
    for a config with fingerprinted fields, refusing a config whose fields
    have no stable fingerprint (`Error::permanent`, traced as a `warn` event
    with the field name and the failed invariant, never the value, under a
    `resource.config.validate` span carrying the resource key) before
    delegating to `#[config(validate = path)]`. Fieldless configs still
    return `0`. A fingerprinted field whose type names a hash-ordered set
    (`HashSet`, `FxHashSet`, …) is a compile error — its array order follows
    the per-process hash seed; use `BTreeSet`, a sorted `Vec` or
    `#[config(skip_fingerprint)]` (`HashMap` is fine: object keys are
    sorted). A NaN or infinite float is refused
    (`ConfigFingerprintError::NonFiniteFloat`) instead of aliasing `null`;
    operation-request canonicalization is unchanged.
  - The manager computes a row's fingerprint once, when its configuration
    is registered or reloaded, and stores it with the configuration behind
    the same atomic swap; unit binding, grants and topology acquires read
    the stored value instead of re-encoding the configuration.
  - Canonical JSON (fingerprints and operation requests alike) keeps a raw
    JSON number's exact decimal value — a `RawValue`'s numbers, and a
    `serde_json::Number` should a dependency enable `arbitrary_precision`
    — instead of collapsing it through an `f64`. Canonical bytes change
    only for raw numbers an `f64` cannot hold (integers outside
    `i64`/`u64`, decimals with more digits than an `f64` keeps): such a
    request recorded by an earlier build resolves as a mismatch once,
    nothing sent.
  - Every fingerprint value changes once: a hot reload compares values within
    one process and is unaffected; journaled slots recorded by an earlier
    build under a fingerprint of the old scheme resolve as a contract
    mismatch once (nothing is sent).
  - Migration: replace a hand-written `DefaultHasher` fingerprint with
    `ConfigFingerprint::new().field("name", &self.name)….finish()` and call
    `try_finish()?` from `validate`; give derived configs' field types a
    `Serialize` impl.

- **A single action route to resources advances development packages to
  0.27.0 in lockstep.** `ResourceHandle<R>` is now the only resource
  capability an action context can name; a raw lease (`ResourceGuard<R>`,
  `call::Lease<R>`, `Manager::acquire*`) stays a host-only capability of
  `nebula-resource` and the engine, because a lease bypasses the effect
  journal:
  - `nebula-core`: `ResourceAccessor::acquire_any` and `try_acquire_any` are
    removed; the accessor serves `resource_handle_any` /
    `try_resource_handle_any` (and `has`) only.
  - `nebula-action`: `ActionContextExt::acquire_resource_by_id`,
    `ActionRuntimeContext::resource` (keep `has_resource`), the
    `pub use nebula_resource::ResourceRef` re-export and the raw
    `TestContextBuilder::with_resource(key, value)` are removed.
    `TestContextBuilder::with_resource_manager(Arc<Manager>)` replaces the
    test path: it serves `ResourceHandle<R>`s for the rows registered on a
    real manager (unbound slot identity, the context's cancellation; library
    effect semantics, no journal).
  - `#[derive(Action)]`: a `#[resource]` field must be `ResourceHandle<R>` or
    `Option<ResourceHandle<R>>`. `ResourceGuard<R>` in any wrapper (`Option`,
    `Lazy`, `Option<Lazy<..>>`) fails with "`ResourceGuard<T>` slots were
    removed in 0.27.0; hold `ResourceHandle<T>` — a lease bypasses the
    effect journal". `Lazy` stays credential-only.
  - `nebula-resource`: `HasResourcesExt` (`ctx.resource::<R>()`,
    `try_resource`) and `ResourceRef<R>` are deleted. `ResourceGuard` and
    `call::Lease` are documented host-only (`Lease` is removed in a later
    release).
  - `nebula-engine`: the raw `acquire_any` routes of `EngineResourceAccessor`
    and `LayeredResourceAccessor` and the `JournaledResourceAccessor`
    refusal wrapper are gone. A key a branch scope holds still fails closed
    for a handle (`CoreError::ScopeViolation`), so a branch-scoped payload is
    no longer reachable from an action context at all.
  - `nebula-sdk`: `ResourceGuard`, `ReleaseOutcome` and `Lease` are no longer
    exported from the prelude or `integration::resource`;
    `http::open_stream` / `open_stream_until` take `&ResourceHandle<R>`.
  - **Behaviour change:** `ReadOnly` and `Remote` actions used to be able to
    check out a raw lease; they now reach a resource only through a
    read-only handle — a `Read` unit runs, an `Idempotent` / `Write` unit is
    refused `Permanent` / `NotSent` before any provider call.
  - Migration:

    | Before (≤ 0.26) | 0.27.0 |
    |---|---|
    | `#[resource] db: ResourceGuard<Db>` (or `Option` / `Lazy`) | `#[resource] db: ResourceHandle<Db>` (or `Option<..>`); move provider calls into an `Operation` and `self.db.submit(op)` |
    | `ctx.acquire_resource_by_id::<R>(id).await` | `ctx.resource_handle_by_id::<R>(id)` (`try_resource_handle_by_id` for an optional one) |
    | `ctx.resource(key).await` / `ctx.resources().acquire_any(&key)` | `ActionContextExt::resource_handle_by_id::<R>`, or `resource_handle_any` on the accessor |
    | `ctx.resource::<R>()` / `try_resource::<R>()` (`HasResourcesExt`), `ResourceRef<R>::resolve` | a `#[resource]` `ResourceHandle<R>` field |
    | `impl ResourceAccessor { fn acquire_any / try_acquire_any }` | delete both; implement `resource_handle_any` / `try_resource_handle_any` if the accessor serves rows |
    | `TestContextBuilder::with_resource(key, value)` | register the row on a `Manager`, `TestContextBuilder::with_resource_manager(manager)` |
    | `nebula_sdk::…::{ResourceGuard, ReleaseOutcome, Lease}` | `ResourceHandle` (host code that truly needs a lease depends on `nebula-resource` directly) |
    | `open_stream(&lease, request)` | `open_stream(&handle, request)` |

- **The removal of the `Limited` closure family advances development
  packages to 0.26.0 in lockstep** (MIGRATION P10):
  - Removed from `nebula_resource::rate_limit` and the SDK's
    `integration::resource`: `Limited` (`run`, `run_until`, `run_for`,
    `run_for_until`, `unlimited`, `limits`), `LimitedError`,
    `ResourceLimiter::wrap`, the `Throttle` trait, `NoThrottle`, `OnError`
    and `on_error`. `Verdict` is crate-private: the managed call facade
    derives it from a call's `OperationError`, so it is no longer exported.
  - `RateLimitProfile::InterimPerClosure` and `RateLimitProfile::is_interim`
    are removed; a row reports `PausesOnly`, `PerAcquire` or `PerAttempt`
    (`as_str`: `pauses_only`, `per_acquire`, `per_attempt`).
  - `ResourceLimiter` keeps its pacing and pause API (`rate`, `profile`,
    `ready`, `ready_for`, `penalize`, `penalize_for`), and
    `ResourceContext::limits` / `ResourceGuard::limits` stay for a pause
    signalled outside a call.
  - Migration: return the client itself as the provider's instance and make
    each provider call through the managed call facade — a
    `Manager::handle` (or a derived `#[resource] ResourceHandle<R>` action
    field) and `ResourceHandle::submit(op)`, with one
    `OperationCx::call(cost, ..)` per provider call. `run` becomes
    `cx.call(Cost::ONE, ..)`, `run_for` becomes `Cost::keyed(dimension,
    value)`, `run_until` becomes `Submission::with_deadline`, a `Throttle`
    becomes a call returning `OperationError::throttled` /
    `throttled_key`, `LimitedError` becomes `OperationError`, and
    `unlimited` has no replacement by design. A unit's quota wait ends unsent
    when its row is revoked, suspended or shut down, as a `Limited` wait did,
    and a reload still does not end it.

- **The Journaled action effect default advances development packages to
  0.25.0 in lockstep.** An action that declares no effect contract is no
  longer refused; it may perform effects, but only through resource handles:
  - `ActionEffectContract::Undeclared` is removed. The default is now
    `ActionEffectContract::Journaled(JournalProtocol::V1)`, serialized as
    `{"Journaled":"V1"}`; the old `"Undeclared"` tag no longer decodes.
    `JournalProtocol` (non-exhaustive, `V1`) is re-exported from
    `nebula_action` and its prelude. `ReadOnly` keeps its frozen
    `"NoExternalEffects"` wire tag and `#[action(read_only)]` remains the
    only effect flag; `Remote(..)` is unchanged and stays stateless-only.
  - The Graph-v1 compiler no longer raises
    `PLUGIN_PLAN_GRAPH_V1:UNDECLARED_EFFECTS` (and its activation diagnostic
    and remediation are gone). New plans record the default as
    `{"Journaled":{"protocol_version":1}}`; an unknown protocol version fails
    the plan's integrity check. Because the closed effect grammar grew a
    variant, new plans use compiler epoch 6 (canonical hash version 3), so
    their plan revision ids differ from epoch-5 ids for the same workflow.
    Epoch-5 records stay readable exactly as before and reject a `Journaled`
    effect as non-canonical. `nebula_plugin::RecordedPlanEpochV1` decodes a
    record's version header so a reader refuses an unknown epoch
    (`UnsupportedFormat`) before decoding its body; the engine's plan loader
    does. A reader from before this release decodes the body first, so it
    refuses an epoch-6 record either as an unsupported format or, when an
    action records `Journaled`, as a record decode error — never as a
    readable plan. A plan recorded without an effect field stays
    `PlanActionEffectContract::LegacyUndeclared` and is still refused — it is
    never reinterpreted as `Journaled`.
  - Only handle-routed effects are journaled; a side channel an action opens
    itself is invisible to the engine. Until the engine effect journal lands
    (it now has, for stateless actions — see "Changed"),
    a `Journaled` action of any kind runs with read-only handle authority:
    reads run, and a write through a handle is refused as `NotSent` before
    any provider call. A `Journaled` action cannot take a raw lease: a
    `ResourceGuard<R>` slot, `acquire_resource_by_id` or a raw
    `acquire_any` / `try_acquire_any` fails with a non-retryable
    `CoreError::ResourceUnavailable` pointing at `ResourceHandle<R>`
    (superseded in 0.27.0: those routes no longer exist for any action).
  - The public `ActionRuntime` entry points (`execute_action*`,
    `execute_action_with_node`) still run only explicitly `ReadOnly`
    actions and refuse a `Journaled` one with `EffectRequiresOwner`, as they
    refused `Undeclared`: a caller-supplied context may carry any resource
    accessor. `Journaled` actions run through the engine's node dispatch.

- **One outcome classification for managed calls advances development
  packages to 0.24.0 in lockstep.** A provider call's result is classified
  once and the runtime derives the attempt's sent state, the rate limit's
  verdict, the journal crossing and any re-attempt from it:
  - `OperationError` gains `throttled(retry_after)` (`Exhausted`, `Sent`;
    pauses the quota), `throttled_key(retry_after)` (pauses only the
    attempt's `Cost::keyed` key), `unreachable(detail)` /
    `unreachable_as(kind, detail)` (`NotSent`), `interrupted(detail)`
    (`Transient`, `MaybeSent`), `rejected(detail)` and
    `rejected_as(kind, detail)` (`Sent`, definitive; a retryable kind is
    recorded `Permanent`). `OperationError::new` and a converted `Error`
    are unclassified: `MaybeSent`, and nothing reaches the rate limit.
  - `OperationCx::call(cost, async move |instance, credentials| ..)` makes a
    provider call per attempt and re-attempts only what the classification
    allows — a throttle or an unreachable provider always, an interrupted
    call only for a replay-safe `EFFECT`, a rejection never — within
    `max_attempts` (one by default: no hidden retry) and the unit deadline;
    a throttle's pause is waited out by the next quota booking, never a
    sleep. The closure owns its captures (`'static`).
  - `Attempt::finish(&result)` is the low-level path (a stream finished at
    its head, several steps on one attempt). Removed from the public API:
    `Attempt::settle(SentState)` and `Attempt::report(Verdict)`; `Verdict`,
    `Throttle` and the deprecated `Limited` family stayed in `rate_limit`,
    their migration notes pointing at `OperationError::throttled`, until
    their removal in 0.26.0.
  - `unreachable` and `interrupted` never reset a backoff in progress; a
    unit's folded sent state ignores a throttled attempt that was not its
    last (the provider applied nothing).
  - The SDK HTTP adapter's hand-written retry loop is gone: each exchange
    classifies its answer (connect failure `unreachable`; a lost connection,
    `408` / `425` / `5xx` or a failed body read `interrupted`; `429`, or
    `503` with `Retry-After`, `throttled`; other `4xx` or a body over budget
    `rejected`) and `Request::run` uses `cx.call`. A `5xx` and a body read
    that failed after the head now settle `MaybeSent` instead of `Sent`; a
    `Write` is still `OutcomeUnknown` and a `Read` / `Idempotent` request
    still retryable. `http::send` finishes its attempt itself.

- **The unified resource `Operation` advances development packages to 0.23.0
  in lockstep.** An operation declares only what an execution journal needs,
  and the runtime derives the rest:
  - `Operation` is now `Serialize + DeserializeOwned` with a serializable
    `Output`, and gains `KEY` (required: 1–64 bytes of `[A-Za-z0-9_.-]`,
    alphanumeric at both ends, unique within the resource), `VERSION`
    (default 1), `KEY_WINDOW` (default 24 h, non-zero for `Idempotent`),
    `RECORD_OUTPUT` (default `true`) and `idempotency_key()` (the developer
    part, default `None`). A malformed declaration fails the build at
    `submit` and is refused `Permanent` / `NotSent` at runtime.
    `StreamOperation` gains `KEY`, `VERSION` and `idempotency_key()`, without
    serde bounds.
  - Removed: `EffectOperation`, `EffectContract`, `EffectRecovery`,
    `Recorded`, `IdempotencyKeyPart` (now a `String`), `OccurrenceLabel`,
    `ResourceHandle::submit_effect` / `session_effect`, and
    `SessionSpec::new` / `with_effect` / the `cost()` getter. One `submit`
    and one `session` route each unit by effect and caller authority: a
    journaled row drives `Idempotent` / `Write` units through its
    `EffectJournal` (streamed effects are refused), a read-only row refuses
    them, a library row or `Lease` runs them.
  - Sessions are declared with `SessionSpec::read(name)`,
    `::idempotent(name, &request)` or `::write(name, &request)` plus
    `.cost(..)`, `.idempotency_key(..)`, `.key_window(..)`, `.version(..)`;
    `ResourceHandle::session`'s output is `Serialize + DeserializeOwned`.
  - The journal seam: `EffectRecovery` → `call::journal::Recovery`;
    `JournalIntent` carries `kind` (`UnitKind`), `operation`, `version`,
    `record_output` and a `&str` key part instead of the contract, recovery
    declaration and `Recorded`; `EffectJournal::next_ordinal()`;
    occurrences are one node-wide positional sequence, `unit/v1/#{n:06}`
    (see "Changed"), with the key-sorted JSON of the operation as canonical request. An output
    over 1 MiB is recorded digest-only.
  - `OperationCx::idempotency_key()` (and the new
    `Attempt::idempotency_key()`) also returns a local key — base64url
    SHA-256 of resource, operation key, version and developer part — for an
    unjournaled unit that declares a part. The unit's span names its
    operation by `KEY` (or the session name), not its Rust type.
  - SDK HTTP adapter: `Method::OPERATION_KEY` (`http.get`, `http.post.keyed`,
    …); `Request` and `Response` serialize; the `Idempotency-Key` header of a
    `Keyed` request now carries the key derived from the developer part, not
    the raw part, so its bytes on the wire change.

  Every `Operation` implementation must add `KEY` and serde derives
  (non-intent fields `#[serde(skip)]`; with the SDK alone,
  `#[serde(crate = "nebula_sdk::serde")]`).
- **The managed call facade renames advance development packages to 0.22.0 in
  lockstep.** The resource facade is renamed to its approved names:
  - `ManagedRow` → `ResourceHandle<R>` (`Manager::handle*`) and
    `Managed`/`into_managed` → `Lease`/`into_lease`;
  - `OpCx` → `OperationCx`, `Unit` → `Submission`, `OpError` →
    `OperationError`, `UNIT_DEADLINE_CAP` → `OPERATION_DEADLINE_CAP`,
    `OperationKey` → `IdempotencyKey`, `Attempt::slots` → `credentials`;
  - the effect owner seam → `call::journal` (`EffectJournal`).

  On the action side:
  - the sealed dispatch trait `nebula_action::ResourceHandle` →
    `ResourceActionHandle`;
  - `managed_row_by_id` → `resource_handle_by_id`;
  - `#[action(no_external_effects)]` → `#[action(read_only)]` and
    `ActionEffectContract::NoExternalEffects` → `ReadOnly`, keeping the
    `"NoExternalEffects"` serde tag so stored plan records still decode.

  Behaviour is unchanged. The derive refuses the old field type and flag
  with a hint naming the new spelling.
- **The credential admission epoch advances development packages to 0.21.0 in
  lockstep.** `CredentialOperationStatus::Open` carries `admission_epoch`, the
  contract's use revision: a use admitted at one epoch must not continue at
  another. The backend advances it in the same transaction as every write that
  closes use — every advancing replacement, any change of `reauth_required`, a
  won revoke claim, a provider-egress sentinel (now transactional), and
  threshold escalation — and never moves the row version or `updated_at` for
  it. Display and retry-gate writes leave it. Exhaustion fails closed as
  `CredentialPersistenceError::AdmissionEpochExhausted` or
  `RefreshClaimError::AdmissionEpochExhausted`. Slot guard metadata reports the
  epoch read with the material (`CredentialGuardMetadata::admission_epoch`).

  `CredentialReplacement` no longer carries material bytes, state kind, state
  version, or expiry: `CredentialReplacement::new(expected_version, name,
  reauth_required, metadata, material_transition)`, and new material travels
  only in `CredentialMaterialTransition::Advance { material:
  MaterialUpdate::Replace(CredentialMaterial) }`. `Preserve` and
  `Advance { Unchanged }` leave the stored material byte-identical, so the
  encryption layer re-seals (and lazily rotates keys) only on real material
  writes. Update external `CredentialPersistence` implementations and
  exact-version pins together.

  Migration 0061 adds `credentials.admission_epoch` with 1 on every existing
  row; history is not guessed, so no binding made before the cutover matches
  a later observation. Stop old credential writers before applying migration
  0061 and restart with the new runtime: old writers do not advance the
  epoch, and on PostgreSQL their inserts fail because the backfill default is
  dropped. SQLite skips the PostgreSQL-only 0060. The in-memory claim
  repository cannot advance the epoch on claim transitions; only the SQL
  backends provide the full invariant.
- **Typed credential operation recovery advances development packages to 0.19.0
  in lockstep.** Claims persist refresh or revoke intent before provider dispatch;
  revoke pins the material epoch and has its own reconciliation decisions.
  Credential persistence adds authoritative aggregate/operation snapshots, and
  technical claim/adjudication ports require the operation-specific inputs.
  Update exact-version pins and implementations together. HTTP reconciliation
  requests without `operation` retain their refresh meaning; revoke decisions
  require `operation: "revoke"`. SDK lifecycle responses expose in-flight and
  reconciliation-required states without internal claim authority.

  Reconciliation names the incident it resolves. `reconciliation_required`
  lifecycle states carry an `incident` id, and the reconcile request requires
  it (`ReconcileCredentialRequest::new(incident, decision, evidence)` in the
  SDK, now `#[non_exhaustive]`; `RefreshClaimAdjudicator::adjudicate` takes a
  `CredentialIncidentRef`). A decision resent after a lost acknowledgement is
  answered from its own incident and can no longer resolve a newer incident on
  the same credential; one naming another incident is refused with 409
  `credential-reconciliation-stale-incident`. The resolved-set replay rule is
  removed.

  A refresh write-back re-bases onto a concurrent display-only edit instead of
  failing after the provider rotated the token, in both the resolver and the
  management refresh path. A projection that finds a refresh crossing the
  provider boundary waits up to five seconds for it and serves the refreshed
  material, instead of failing immediately with `operation_blocked`.

  Stop old credential writers before applying migration 0057 and restart with
  the new runtime. Historical claims cannot be reliably classified as refresh
  or revoke: unresolved legacy incidents remain blocked and reject typed
  adjudication. Explicitly delete the affected credential and acquire a new
  credential id after verifying the provider state. This change does not yet
  provide durable acquisition reservations or command receipts.
- **Resource rate limiting and stored-resource activation advance development
  packages to 0.20.0 in lockstep.** `ResourceRow` gains `topology` and
  `resilience_override` (migrations 0058–0060: operator settings, cross-process
  resource status, PostgreSQL rate limits). `RegistrationSpec` gains
  `rate_limit`; `RegisterRequest` gains `topology`, `resilience_override`,
  `limit_key` and `row_id`; `ResourceFactory` gains `validate_topology`,
  `resilience_policy`, `validate_resilience_override` and
  `validate_credential_bindings`. The resource status
  seam is async and reads worker-published status from storage. The pool
  `WarmupStrategy` default is now `Sequential` and every strategy is honoured,
  including by a background warmup when a stored row activates. Exact-version
  SDK consumers and external implementations of `ResourceStore` or
  `ResourceFactory` must update together.
- **Durable credential reauthentication advances development packages to 0.18.0
  in lockstep.** Refresh claims and sentinel incidents are owner-qualified, and
  threshold escalation now records the incident and advances the credential to
  `ReauthRequired` atomically. `RefreshClaimStore::try_claim` and
  `RefreshClaimAdjudicator::adjudicate` take `CredentialSelector`; reclaim
  authority moves to the separate `RefreshClaimReclaimer` port. Exact-version
  SDK consumers and external implementations of these technical ports must
  update together.
- **Workspace membership management advances development packages to 0.17.0 in
  lockstep.** The API membership authority now requires parent-qualified list,
  upsert, and removal operations for explicit workspace grants. The storage
  port enforces current organization membership, live parent resources, and
  grant cleanup during organization-member removal as one atomic authority.
  The server exposes the new workspace-member routes through the same durable
  tenant directory used by RBAC. Exact-version SDK consumers and external
  implementations of either technical membership trait must update together.
- **Tenant provisioning advances development packages to 0.16.0 in lockstep.**
  `WorkspaceStore` gains a parent-qualified active-slug lookup, and first-party
  storage gains the object-safe `TenantProvisioningStore` atomic boundary.
  InMemory, SQLite, and PostgreSQL now create an organization, its default
  workspace, and initial owner as one replay-safe operation. The server wires
  one backend-consistent tenant directory and offers an explicit operator
  bootstrap for an existing verified user. Workspace writers also enforce one
  active default per organization across every backend. Exact-version SDK consumers and
  external implementations of the technical storage traits must update every
  Nebula pin and implement the new lookup together.
- **Tenant membership advances development packages to 0.15.0 in lockstep.**
  The storage port replaces raw membership writes with typed, backend-guarded
  organization and parent-qualified workspace mutations. Organization writes
  cannot remove the last owner or administrator, role decoding fails closed,
  and authorization reads observe organization and workspace evidence in one
  logical snapshot. The API membership port removes its workspace-only lookup
  and unguarded mutation primitives. Exact-version SDK consumers and renamed
  leaf fixtures must update every Nebula pin together.
- **Credential management advances development packages to 0.14.0 in
  lockstep.** External callers can no longer invoke semantic mutations on
  `CredentialService` or construct its scheme factory. Submit `CredentialCommand`
  through an authority-bound `CredentialController`; public reads, binding
  validation, and slot projection remain technical surfaces. Worker projection
  now lives under `runtime::projection` and cannot construct management,
  refresh, or lease authority. Exact-version SDK consumers and renamed leaf
  fixtures must update every Nebula pin together.
- **Expression evaluation advances development packages to 0.13.0 in
  lockstep.** Evaluation now works on `RuntimeValue` instead of
  `serde_json::Value`, the `BuiltinFunction` contract takes `Argument`s and
  returns bounded output through `BuiltinOutputBuilder`, the `ExpressionError`
  taxonomy drops four variants and splits `EvalError`, and `Evaluator`/`eval`
  leave the supported surface (`BuiltinRegistry` becomes crate-private).
  Templates gain `{% if %}` / `{% for %}` blocks, methods, optional chaining,
  and namespaces. Exact-version SDK consumers and renamed leaf fixtures must
  continue to update all Nebula pins together; the crate changelog carries the
  full detail.
- **Credential reconciliation advances development packages to 0.12.0 in
  lockstep.** `CredentialController::new` takes the adjudicator and audit-sink
  dependencies it needs for the reconciliation command (two additional
  parameters); `RefreshClaimError` is now `#[non_exhaustive]`; and the
  engine's `credential` module with its `default_in_memory_coordinator`
  constructor is removed — `CredentialController` is the sole management
  writer of refresh-claim state, and test/desktop composition builds its
  in-memory coordinator where it is used. Exact-version SDK consumers and
  renamed leaf fixtures must continue to update all Nebula pins together.
- **Free-text error strings leave durable execution state and the journal,
  advancing the workspace to 0.11.0 in lockstep.** `ErrorEnvelope` replaces the
  `String` in `NodeAttempt::error`, `AttemptOutcome::Failure::error`,
  `JournalEntry::{NodeFailed, ExecutionFailed}::error`, and
  `NodeExecutionState::error_message`; `NodeAttempt::complete_failure` and
  `ExecutionState::mark_setup_failed` take one. A record carries a typed
  `ErrorCode`, its category, retryability, and a bounded control-escaped
  `redacted_message`. It deliberately does not walk the error's `.source()`
  chain, which is how provider text and PII reached storage, the journal,
  OnError payloads, and spans. Two consequences to plan for. When the failure
  is a typed `ActionError` (direct or wrapped by the runtime dispatcher), the
  record still carries that action's own code, category, and retryability —
  what is gone is the free-text detail (which credential, which field). A row
  persisted by an older build is refused rather than read, so such an
  execution fails closed on resume with a typed decode error.
  Drain or re-run pre-upgrade executions before upgrading. Note also that
  `ExecutionStatus::ExplicitFail::message` is unchanged: it holds the author's
  termination reason, not captured provider text.

  Six producers that built an `ActionError::Validation` detail from a
  `serde_json::Error` (the state and turn-state decode failures, three
  webhook provider bodies for generic, Slack, and Stripe, plus Slack's own
  `url_verification.response` reply) now publish a value-free summary
  instead.
  `serde_json::Error`'s `Display` embeds the offending value, quoted and
  uncapped, so a secret inside a stored state or a webhook body reached logs,
  spans, and the durable error record through `Validation`'s `Display`.
  `Validation`'s rendered shape is unchanged; only the detail text differs, and
  it keeps the failure kind and the parser position. Read a raw decode message
  from the error you caught, not from `detail`.

  Seven more decode paths stop publishing the text they choked on.
  `nebula_storage_port::StorageError`'s `From<serde_json::Error>` no longer
  forwards the decoder's `Display`, so a decode failure reports the failure kind
  and the parser position instead of the offending value. `control_dispatch`'s
  persisted-`status` decode and the daemon execution sink's identical read
  both name the shape mismatch in a framework-authored phrase, because each
  `Internal` variant is ack-failed and its text becomes the durable
  `error_message` or the dispatch-failure log line; the same phrase now
  carries that value-free summary in parentheses. The two `resume`-path state
  loads (`satisfy_signal_waits`, `cancel_dangling_nodes`) do the same for the
  `Deferred` reason a stuck control command carries. `timer_scan`'s
  overdue-row sweep and `deserialize_stored_result`'s persisted-result decode
  log the summary instead of interpolating the raw decode error. Direct
  `Serialization(…to_string())` constructors in `crates/storage/src` bypass
  the `StorageError` conversion and are not fixed here.

  A wait timeout's OnError input payload now carries the failure envelope's full
  `Display` (`CODE: message`) instead of its message alone, matching the
  action-failure path, so one handler parses one shape either way. A handler
  that matched on the payload text sees the code prefix from this release on.

  The envelope's guarantee is the type's, not the writer's. Decoding refuses a
  `redacted_message`, `code`, or `source_codes` entry that exceeds the 512-byte
  bound or carries a character the encode side always escapes, so a durable row
  that did not come from this build's encoder fails closed instead of rendering
  unbounded or line-forging text into logs and API bodies. The escaped set now
  covers bidirectional overrides, zero-width and joiner characters, and the
  line and paragraph separators, in addition to control characters; they are
  stored as `\u{…}` escapes. A `code` or `source_codes` entry outside that
  invariant is normalised on encode the same way, so every record `new` builds
  reads back. `nebula_error::ErrorCategory` gains `ALL`, a slice of every
  variant kept honest by an exhaustive match, and now decodes from an
  owned string as well as a borrowed one, so `serde_json::from_value` works on
  an `ErrorEnvelope`; `ExecutionState` still needs `from_str` because its node
  keys borrow. `nebula_execution::ExecutionError::Serialization` renders the
  constant `serialization failed` and keeps the decoder error as its `source`.

  The value-free `serde_json::Error` summary is one function,
  `nebula_error::decode::value_free_decode_summary`, behind a new optional
  `serde_json` feature on `nebula-error`; `nebula-action`, `nebula-storage-port`,
  and `nebula-engine` enable it. No new crate enters the dependency graph.

- **Checkpoint API removal advances development packages to 0.9.0 in lockstep.**
  Remove `CheckpointPolicy` imports and `with_checkpoint_policy` calls; the
  admitted metadata getter is also removed. `OnePass`, `Stepwise`, and
  `ForcedHandoff` had no end-to-end runtime implementation. No replacement
  authoring selector is provided. Historical metadata and plan tags retain their
  original encoding and identities, but non-default records cannot readmit or
  project into an executable graph. Existing runs with such contracts cannot
  resume under this runtime. The supported durable graph boundaries and the two
  retry layers remain unchanged; `ActionResult::Retry` is intentionally absent.
  See [migration guidance](crates/action/README.md#checkpoint-and-retry-migration).
- **The prior foundation migration moved the workspace from 0.5 to 0.6 in
  lockstep.** Exact-version SDK consumers and renamed leaf fixtures must
  continue to update all Nebula pins together.
- **Shared metadata admission and wire v2 advance the workspace to 0.7.0.**
  The upcoming, unreleased 0.7 release carries these breaking changes; the
  workspace package version and exact SDK/renamed-leaf fixture pins are bumped
  together in this change. `MetadataDraft::bind_schema`
  now returns `Result<BaseMetadata<K>, MetadataBuildError>` and requires
  `K: Serialize`; recorded decoding requires `K: FromStr + Serialize`.
  Categories, tags, links, deprecation chronology, canonical bytes, and complete
  record depth are checked at admission. Deprecation fields become private,
  with typed removal/replacement setters; independent `documentation_url` and
  free-form `sunset` storage are removed. `PluginManifestBuilder` no longer
  implements `Deserialize`, and `ManifestError::InvalidKey` loses its parser
  payload/source. New metadata errors carry closed field locations.
  Shared records and manifests require `metadata_wire_version: 2`; leaf records
  nest `base` and reject legacy flat, unversioned, positional, and unknown-field
  evidence. Use bounded slice/reader ingress and fresh-definition readmission.
  Historical plugin compiler/plan records and their hashes remain unchanged.
  Credential service `TypeCapabilities` adds public `interactive` and `dynamic`
  booleans, which Rust struct literals must now supply; discovery projects all
  five registry capabilities, while this Serialize-only type adds no first-party
  decode incompatibility.
  `CredentialMetadataAdmissionError::PropertiesSchema` changes its numeric
  discriminant from `0` to `1`, breaking numeric casts such as `as isize`;
  match the named variant instead of using its ordinal as an error code.
  See the [metadata breaking migration](crates/metadata/README.md#breaking) and
  [SDK migration guidance](crates/sdk/README.md).
- **Catalog-leaf metadata now has one-way admission.** Action, Credential, and
  Resource authors return schema-free `*MetadataDraft` values. The owning
  action factory, credential registry, or resource factory derives the schema
  from `Action::{Input, Output}`, `Credential::Properties`, or
  `Provider::Config`, checks identity and package invariants, and produces the
  immutable admitted `*Metadata`. The old terminal metadata builders,
  schema-taking constructors, schema setters, and public admitted-field
  mutation are removed. `BaseMetadata` and admitted leaf metadata are
  Serialize-only; persistence decodes into `Recorded*Metadata`, whose fields
  are evidence and must match a freshly admitted definition before use.
- **Schema values have authored, valid, resolved, and typed phases.**
  `FieldValue` / `FieldValues` are replaced by `ValueTree<E>` and the
  `AuthoredValue`, `ValidValues`, `ResolvedValues`, and final Rust-value
  transitions. `validate(AuthoredValue)` consumes input and prepares aliases,
  transforms, declared secrets, and programs exactly once. `resolve(context)`
  or data-only `resolve_data()` consumes `ValidValues`, completes every pending
  invariant, and returns schema-bound, expression-free `ResolvedValues` before
  trusted typed decoding.
- **Literal data and template authoring are separate inputs.**
  `AuthoredValue::from_data` never interprets template-looking strings or
  expression-shaped objects as code. `from_template_json` is the explicit
  authoring path and still requires the exact schema node to allow a program.
  Expression results re-enter as data, not recursively executable syntax.
  Authored serde and tree canonical identities use version 2; the separate
  durable `canonical_json_v1` plan contract is unchanged.
- **Typed secret extraction is explicit and cannot stage plaintext in an
  ordinary `serde_json::Value`.** A `#[property(input(secret))]` field must use an
  owned, zeroizing type that implements `SecretInput` (for example the
  credential `SecretString`). Normal `into_typed` rejects protected leaves;
  `into_typed_exposing_secrets` is the audited trusted boundary and feeds the
  target deserializer directly. Debug, wire, diagnostics, and error source
  chains remain protected even when a declared-secret value is malformed.
- **Credentials receive typed properties, not schema proof objects.**
  `Credential::Properties` is now `HasSchema + DeserializeOwned`; the runtime
  performs literal-only preparation and one trusted typed decode before calling
  `Credential::resolve(&Properties, ...)`. Initial OAuth token acquisition and
  refresh use separate injected authorities, so acquisition cannot enter the
  refresh coordinator's provider-to-persistence critical section. The built-in
  OAuth credential supports only Authorization Code with mandatory PKCE S256
  and Client Credentials. Device flow is removed rather than advertised as a
  dead capability.
- **Action and Resource preparation is owned by the exact selected factory.**
  Internal `ActionInput` may carry raw wire data or already-resolved values, but
  it is not an SDK authoring type. An action handle prepares and typed-decodes
  input into an opaque `PreparedActionInput` bound to that exact handle, so an
  equal schema from another factory grants no dispatch authority. Resource
  validation and registration reuse the selected `ResourceFactory`'s cached
  `R::Config` schema and pass only the internally decoded typed config onward;
  direct public JSON manager admission is removed.
- **Expression syntax is part of program identity.** `ProgramSyntax` preserves
  automatic, expression, and template parsing explicitly. A template remains
  string-valued even when it contains one expression. Authored wire-v2 expression
  entries require `syntax`; tree-v2 identities retain it. `CompiledProgram`
  retains source and syntax while sharing parsed program state through `Arc`.
  Evaluation is bounded by source/token/AST/result/depth ceilings plus a
  per-call step budget. Context
  policy may tighten, never raise, the engine ceiling. Durable JSON-v1 and
  recorded workflow parameter encodings remain unchanged.
- **Schema discovery and catalog construction are checked.**
  `HasSchema::schema` / `schema_of` return `Result`; construction failures
  propagate through action, credential, resource, and plugin discovery.
  `BaseMetadata` fields are private, names are checked through `MetadataName`,
  and lifecycle invariants are enforced while drafting and while decoding
  recorded evidence. There are no admitted-state setters or direct
  `BaseMetadata` deserialization escape hatches.
- **Core action input contracts advance to catalog version 2.0.0.** The core
  plugin bundle and its eleven newly declared input schemas advance together;
  `core.delay` keeps its unchanged 1.0.0 interface. These entity versions are
  independent of the Rust package version. Recorded plans retain their exact
  revisions rather than silently adopting different schemas.
- **Root shapes and uncertainty are explicit.** Unit types describe `null`,
  empty braced records describe objects, and primitives retain exact domains.
  `explain_assignable` / `explain_successor_of` replace binary compatibility
  shortcuts with `Yes`, `No`, and `Unknown`. Graph-v4 plans explicitly admit
  scalar schema descriptors; historical records retain their original shape
  and identity rather than becoming unit inputs implicitly.
- **Rule and expression evaluation cannot certify deferred work as success.**
  `EvaluationOutcome` preserves pending checks; full evaluation rejects missing
  context/evaluators. `CompiledProgram` retains bounded parsed syntax, evaluation
  intersects runtime policies, and JSON numeric comparisons avoid rounding
  integer operands through `f64`. Regex rules and transformers are checked at
  construction. See [schema migration details](crates/schema/CHANGELOG.md) and
  [validator migration guidance](crates/validator/docs/migration.md).
- **Validation paths are complete RFC 6901 pointers and validator invariants are
  fallible.** Root is `""`, `"/"` is an empty-key property, array indices are
  pointer segments, and `~` / `/` are escaped as `~0` / `~1`. Strict wire decode
  uses `FieldPath::from_pointer`; authored dot/bracket shorthand must opt into
  `FieldPath::parse`. Invalid regexes and inverted/incomparable numeric,
  string-length, or collection-size ranges now return typed construction errors
  instead of creating impossible validators.
- **Revision-catalog insertion is semantic-JSON idempotent and first-writer
  byte preserving.** Reinserting the same immutable plan/flavor identity with
  JSON that differs only in whitespace or object-key order returns
  `AlreadyPresent`. Different parsed content returns `ContentConflict`. The
  first accepted bytes remain authoritative and exact loads return them
  unchanged; idempotence never canonicalizes or rewrites durable records.
- **`nebula-sdk` is the only supported Rust dependency surface.** Integration
  authors migrate to its persona modules and draft metadata types. Internal
  admitted metadata, validated/resolved value proofs, erased `ActionInput`,
  prepared input tokens, registries, factories, persistence ports, and
  authority-bearing runtime types are removed from the curated SDK perimeter.
  Technical workspace crates may still expose them for first-party composition,
  without a separate compatibility promise.

- **Resource teardown has one consuming hook.** `Provider::shutdown(&Instance)`
  is removed; move flush, drain, close, and task joins into
  `Provider::destroy(Instance, TeardownCx)`. The instance stays consumed on
  error and is not retried. `TeardownCx::deadline` remains a
  `std::time::Instant`; the corrected Tokio timeout example uses
  `tokio::time::timeout_at(cx.deadline.into(), work)`.
- **Guards can only be acquired through the manager.** The public
  `ResourceGuard::{owned,guarded,guarded_with_permit,detach}` methods are
  removed. Acquire through `Manager` and release or drop the guard; extracting
  an instance would bypass lifecycle ownership. `generation()` now returns
  `u64` instead of `Option<u64>` because every admitted guard has a generation.
- **Custom topologies participate in retained ownership.**
  `Topology::create_entry` now receives `&RetainedStore<Self::Entry>` and returns
  `Result<CreatedEntry<Self::Entry>, Error>` instead of a raw entry.
  `into_instance(Entry) -> Instance` becomes
  `into_owned_instance(Entry) -> Option<Instance>`: return `Some` only for the
  final owner. Store retained roots in the supplied store; the credential hook
  also receives that store. The new `quiesce()` hook stops topology policy work;
  physical instance teardown remains in `Provider::destroy`.
- **Registry lookups no longer grant lifecycle authority.**
  `Registry::{register,remove,remove_for,clear}` and `ManagedHandle` become
  internal. Use manager registration/removal methods. Public
  `LookupOutcome::Found` and `PinnedLookup::Found` now contain
  `ManagedResourceView` instead of `Arc<dyn ManagedHandle>`; its diagnostic
  accessors replace lifecycle-handle access. `Manager::get_any` likewise
  returns a diagnostic view instead of a lifecycle handle.
  `ShutdownError` no longer implements `UnwindSafe` or `RefUnwindSafe`;
  callers must not rely on those auto-trait bounds around retained failures.
- **Rotation metrics are framework-owned terminal accounting.** The former
  `metrics::SlotDispatchOutcome` is removed and
  `ResourceOpsMetrics::{record_slot_refresh_outcome,record_slot_revoke_outcome}`
  become internal. Inspect snapshots and the public dispatch outcome instead
  of recording attempts manually. Terminal outcome labels grow from three to
  four: `success|failed|timed_out|abandoned`. Accepted observer deferral has
  separate counters and is never a terminal `abandoned` label. Terminal
  recording follows queue-owned settlement even after the observer returns;
  dashboards must not treat an immediate deferred observation as a terminal
  failure or add it to the eventual terminal attempt count. The dispatch
  latency histogram measures admission through the caller's terminal or
  deferred observation, including queue wait; a deferred sample is not hook
  completion latency. Its outcome labels include `deferred` alongside the
  four terminal labels, so its series budget differs from attempt counters.
- **Slot failure events carry typed, secret-free diagnostics.**
  `SlotRefreshFailed` and `SlotRevokeFailed` replace `error: String` with
  `kind: ErrorKind` and `message: SecretFreeMessage`. Match the kind for
  classification and use `message.as_str()` for display.
- **Credential-bearing custom topologies must define revoke ownership.**
  `Manager::register` now fails closed with `ErrorKind::Permanent` whenever a
  resource declares credential slots and its non-pooling topology does not
  report `handles_own_revoke()`. This also applies while all declared slots are
  unbound: slot declaration is a lifecycle capability, not proof of a current
  binding. Custom topology authors must either implement their revoke policy
  and return `true`, or use a pooling topology whose revoke fence is owned by
  the framework.
- **Resource release now reports accepted deferral as a value.**
  Before: `ResourceGuard::release() -> Result<(), Error>` represented accepted
  deferral as `ErrorKind::DeferredCleanup`. After:
  `ResourceGuard::release() -> Result<ReleaseOutcome, Error>` returns
  `ReleaseOutcome::{Completed, Deferred}`.
  Match `ReleaseOutcome::Completed`, `ReleaseOutcome::Deferred`, and a wildcard
  arm because the enum is non-exhaustive. `Deferred` means the queue owns the
  bounded, best-effort cleanup but completion is not guaranteed; the consumed
  guard is gone and callers must never retry the release.
- **Credential-slot dispatch preserves accepted deferral.** Before:
  `Manager::{refresh_slot,revoke_slot}* -> Result<(), Error>` erased whether
  accepted work completed. After these methods return
  `Result<SlotDispatchOutcome, Error>`, where `Completed { drain }`,
  `TimedOut { drain }`, `Deferred { drain, reason }`, and
  `Abandoned { drain }` preserve terminal execution, observer deferral, queue
  abandonment, and the exact `SlotDrainOutcome`. The lower-level `RevokeTail`
  variants likewise carry the drain result. Credential fan-out reports these
  states through `RotationOutcome` accessors, with `drain_timed_out()` and
  `observation_timed_out()` as orthogonal counts;
  external `RotationOutcome` struct literals are no longer supported.
- **Custom topology credential hooks return typed faults.** Before:
  `Topology::dispatch_credential_hook(...) -> Result<(), Error>`. After:
  `Topology::dispatch_credential_hook(...) -> Result<(), HookFault>`, where
  `HookFault::Failed(Error)` preserves author failures and
  `HookFault::TimedOut` preserves topology-owned execution timeout. Existing
  `Error` returns migrate with `?` through `From<Error> for HookFault`.
- **Retained cleanup failures are separately observable.** The non-exhaustive
  `ResourceEvent` adds `RetiredCleanupFailed { key, slot, kind, .. }` for
  framework cleanup that fails, times out, or is abandoned after a credential
  hook has already settled. Downstream event matches must retain a wildcard
  arm and match this data-bearing variant with `..`.
- **Row-retirement failures are observed where they settle.** `ResourceEvent`
  adds `ResourceTeardownFailed { key, origin, stage, kind, message, .. }`.
  Replacement, removal, shutdown, and manager-drop cleanup no longer rely on
  the eventual shutdown return to surface a failure; every failing row/stage
  emits independently while `ShutdownError` retains the first typed failure.
  Messages are fixed `SecretFreeMessage` values. Lease-accounting poison is a
  distinct restart-required, fail-closed stage; healthy siblings still tear
  down. `Removed` now explicitly means registry-unpublished, not physically
  destroyed. Dropping an open manager no longer queues teardown into the
  supervisor it is about to abort; it emits one `ManagerDrop` abandonment per
  remaining row. Use `graceful_shutdown` when physical teardown is required.

#### 0.5 to 0.6 migration examples

Metadata authors now return intent; the owning factory admits it:

```rust
// 0.5
fn metadata() -> ActionMetadata {
    ActionMetadata::builder(action_key!("acme.send"), "Send", "Send a message")
        .with_schema(schema_of::<Input>())
        .with_output_schema(schema_of::<Output>())
        .build()
}

// 0.6
fn metadata() -> ActionMetadataDraft {
    ActionMetadataDraft::new(
        action_key!("acme.send"),
        metadata_name!("Send"),
        "Send a message",
    )
}
```

Schema preparation now makes data/template intent and every consuming phase
explicit:

```rust
// 0.5
let resolved = schema.validate(values)?.resolve(context).await?;

// 0.6: literal data
let authored = AuthoredValue::from_data(json)?;
let valid = schema.validate(authored)?;
let resolved = valid.resolve_data()?;
let input: Input = resolved.into_typed()?;

// 0.6: explicitly authored templates
let authored = AuthoredValue::from_template_json(template_json)?;
let resolved = schema.validate(authored)?.resolve(context).await?;
```

Credentials no longer inspect generic values or receive `ResolvedValues`:

```rust
// 0.5
async fn resolve(values: &FieldValues, ctx: &CredentialContext) -> Result<_, _>;

// 0.6
type Properties = OAuth2Properties;
async fn resolve(properties: &OAuth2Properties, ctx: &CredentialContext) -> Result<_, _>;
```

Persisted metadata is recorded evidence, never reconstructed authority:

```rust
let recorded: RecordedActionMetadata = serde_json::from_slice(bytes)?;
let fresh = selected_factory.metadata();
let admitted = recorded.readmit_against(fresh)?;
```

### Removed

- `ErrorKind::DeferredCleanup` and `Error::deferred_cleanup`; accepted cleanup
  is represented by `ReleaseOutcome::Deferred` or
  `SlotDispatchOutcome::Deferred` instead of an error.

### Fixed

- **Shutdown failures remain failures.** The standalone worker cancels its
  runtime when signal registration fails and aborts/joins its owned task after
  a drain timeout. HTTP handlers and streaming connections share one drain
  deadline; exceeding it produces a server error after owner cleanup rather
  than a successful exit. These are host lifecycle fixes, not an overall
  process-termination guarantee or combined API/worker launch.

- **Journaled requests canonicalize without losing or hiding members.** The
  canonical request of an `Operation` was built from `serde_json::to_value`,
  which keeps only the last member of an object that writes one key twice (a
  `#[serde(flatten)]` collision, a hand-written impl), so two different
  requests could share canonical bytes and a changed effect would replay
  instead of reporting a mismatch; the 1 MiB cap was also checked only after
  the whole request had been materialized twice. A streaming serializer now
  writes the canonical form directly, refuses a duplicate key (`Permanent`,
  nothing echoed) and stops as soon as the output crosses the cap. The bytes
  of every valid request are unchanged. A `serde_json::value::RawValue` in a
  request is canonicalized as its text is parsed, under the same duplicate-key
  refusal and cap, instead of being parsed into a JSON value first. The HTTP
  adapter's `Request` also
  sorts its headers by name in its journaled intent (a repeated name keeps its
  values in order), so the same request built in another header order no
  longer resumes as a mismatch.

- **`OperationCx::call` no longer turns definite outcomes into ambiguous
  ones.** A retry refused by the execution owner (an unknown outcome once a
  stable-key window expired, a closed owner, a mismatch) ended the call with
  the retryable error of the previous attempt, letting a caller resubmit; it
  now ends with the owner's refusal, and a throttle before it no longer folds
  the unit `Sent` (which turned a `Write`'s retryable owner refusal into an
  unknown outcome). And a throttle whose rate-limit report
  a stalling shared limit store held until the unit deadline settled the unit
  as ended abnormally (`MaybeSent`, an unknown outcome for a `Write`, an
  ambiguous journal crossing); it now settles as the throttle it was.

- **An effect that was provably never sent no longer spends its invocation
  budget or expires into `OutcomeUnknown`.** The operation ledger counted every
  grant against `max_invocations` and checked the recovery and stable-key
  windows on every re-grant, so a budget-one `Write` became `OutcomeUnknown`
  after a single local refusal recorded as `BeforeBoundary`, and a slot that
  never crossed expired although nothing had reached the provider. Now only
  calls that may have crossed spend the budget, and the windows bind only once
  a call may have crossed; a never-crossed slot stays grantable at any age,
  bounded by a total of `OperationProtocolRecord::GRANT_CEILING` (10 000)
  grants whose refusal is `RecoveryExhausted` with no state change. Applies to
  every ledger backend and to the remote-effect driver, whose first possibly
  crossing call now takes its deadline from its own grant. Remaining
  limitation: after a late first crossing the windows are still measured from
  preparation, so such a slot fails closed early.

- **A resource lease is no longer handed out after a revoke that straddled
  its create.** A resident or bounded acquire whose create was in flight when
  `taint_slot`/`revoke_slot` returned now fails with `Revoked` (or `Cancelled`
  after a removal or shutdown) instead of serving the revoked credential; the
  built entry is released normally and the recovery gate is not tripped. A
  `Limited::run*` wait on a revoked, removed or shutting-down row now ends with
  a `Cancelled` limit error instead of holding the revoke or shutdown drain for
  the length of a provider pause; `reload_config` now serializes with acquire
  admission.

- **Resource and action slots join a refresh in flight.** Slot projection
  refused every new use while a refresh crossed the provider boundary, so each
  refresh was an outage for the resources and actions using the credential,
  and resource activation treated it as a lost credential and retired the
  serving registration. Projection now decides through the same
  credential-owned classification as the resolver: it joins the refresh for up
  to five seconds and serves the refreshed material, or answers the new
  transient `CredentialSlotResolveError::RefreshInFlight { retry_after }`.
  Revoke and reconciliation are still refused at once.
- **A credential admission reads its material and operation status in one
  statement.** `CredentialPersistence` gains a defaulted
  `get_with_operation_status`, which the SQLite and PostgreSQL adapters answer
  with one joined statement and the encryption, audit and cache layers
  forward. The resolver admits on it (one statement instead of two) and slot
  projection drops from three statements to two, keeping the secret-free
  checks ahead of decryption; the status now describes exactly the material
  returned. Measured on one host, this halves admission latency and doubles
  its throughput on both backends.
- **The PostgreSQL credential pool size is configurable.**
  `NEBULA_CRED_DB_MAX_CONNECTIONS` (default `10`, the previous fixed value)
  bounds the pool every admission reads through, in the server and the worker;
  `PgCredentialPersistence::connect_sized` / `connect_with_sized` take it.
- **Node retries honour the attempt's own retry hint.** A retryable
  `ActionError` carrying a `backoff_hint` (a provider's `Retry-After`, or a
  resource rate-limit pause surfaced through `ResourceUnavailable::retry_after`)
  was retried on the policy's backoff alone, burning attempts against a quota
  that was still closed and failing the node early. The retry delay is now the
  larger of the policy backoff and the hint, capped at the policy's
  `max_delay_ms`.
- **A pool's `max_size` now bounds its row identity, not one registration.**
  A same-identity replacement (credential refresh, new stored version, reload)
  takes over the displaced registration's checkout budget before it is
  published, so leases the displaced registration still holds keep counting and
  repeated replacements no longer stack a fresh `max_size` each; idle refill
  and warmup count those leases too. A smaller `max_size` converges as they
  return. `Topology` gains defaulted `inherit_from`, `leases_out` and
  `live_instances` hooks.
- **Resident live generations are counted and bounded.** Guards hold `Arc`
  aliases of the master, so masters displaced by a reload or recreate lived
  without bound while leased. `ResourceHealthSnapshot::live_instances` reports
  them, and no successor is built past four live masters: a live master keeps
  serving its old config, a dead one answers `Backpressure`. Docs that claimed
  one shared instance, or that a reload waits for liveness to fail, are
  corrected, and the credential-rotation guide names the window in which
  built resources keep serving a credential that turned `ReauthRequired` or
  blocked new use without a material change.
- **Retained lease fencing is generation-local.** A live lease or poisoned
  counter now fences only its own retained generation. Ready siblings are
  transferred by incremental cleanup independently and exactly once; terminal
  close likewise tears down healthy siblings before reporting poisoned
  accounting. Every transition that publishes a ready retirement wakes a
  parked cleanup observer. `RetiredDrain` is internally `#[must_use]` so a
  removed owner cannot be discarded silently.
- **Credential-hook admission is cancellation-safe.** A refresh or revoke
  observer timing out or being dropped after queue admission no longer
  returns a retryable hook error or loses terminal observability. The queue
  owns admitted execution and records exactly one eventual terminal
  metric/event; the immediate fan-out may report `deferred` without
  double-counting it as a terminal attempt. `RotationOutcome` exposes
  `drain_timed_out()` and `observation_timed_out()` as orthogonal counts,
  excluded from `dispatched()`, and reports terminal queue loss separately
  through `abandoned()`.

- **`task db:up` / `db:down` / `db:up:cache` were broken.** `Taskfile.yml`
  points `COMPOSE_LOCAL` at `deploy/docker/docker-compose.yml`, which commit
  `b1138dff` ("chore: remove stale docs") deleted as collateral alongside the
  genuinely stale blueprints. The local Postgres (+ optional Redis `cache`
  profile) stack is restored, on `postgres:17-alpine` to match the major that
  `test-matrix.yml` runs against instead of the 16 it was deleted on.
- **SQLite migration README documented a destructive, wrong procedure.** It
  claimed `0027_port_adapter_schema.sql` is byte-identical to
  `crates/storage/src/sqlite/schema.sql` and told the reader to regenerate it
  with `cp` on every port-schema change. The two have legitimately diverged —
  later port changes landed as migrations 0032–0035 — so following the
  instruction would rewrite an already-applied migration and duplicate them.
  The README now states the real invariant (replaying the migration chain must
  end in the same schema `init_schema` builds in one shot, verified by
  `pragma table_info`) and its "schema parity" section documents the four
  deliberately PostgreSQL-only migrations instead of claiming total parity.

- **Plugin load order was not deterministic across registries describing the
  same graph.** `dependency::resolve` sorted the *nodes* by key but left each
  node's edge list in manifest declaration order, so the DFS emitted
  dependencies in the order they happened to be declared. Two registries with
  the same plugins and the same dependency relationships could freeze to
  different `load_order`s — and therefore different `PluginSet` identities.
  Edge lists are now sorted (indices are assigned in ascending key order, so
  this sorts by dependency key) and deduplicated; a key declared more than once
  is still version-checked per occurrence but walked once.
- **A cargo feature changed the wire shape of a versioned config.**
  `nebula_log::Config::telemetry` is `#[cfg(feature = "telemetry")]`, so a
  `schema_version: 1` config serialized to `{"telemetry": null, …}` from a
  telemetry-enabled build and omitted the key otherwise. The field is now
  `skip_serializing_if = "Option::is_none"`, so v1 output is identical in both
  builds. The schema snapshot tests now hold as a cross-feature contract.
- **Stale source-text assertion in the Postgres refresh-retry test.** The
  snapshot statement gained a `material_epoch` column, which broke a verbatim
  `SELECT version, reauth_required, record_state` match. The test now asserts
  each required column is read in that one statement, which is the actual
  guarantee (the clock sample must come from the statement that observes
  version / reauth / record state); column order and extra projections are not
  part of it.

- **Library-first: doc-output collision** — the `nebula-worker` binary target
  and the `nebula-worker` library both emitted `doc/nebula_worker/index.html`,
  so one silently clobbered the other's published documentation. The binary now
  sets `doc = false` (no public API surface; the library carries the docs).
- **Library-first: 72 broken intra-doc links** repaired across the workspace
  (private-item docs), so `cargo doc --document-private-items` is warning-clean.

- **Plane-A OAuth `redirect_uri` missing `/api/v1` prefix (P2,
  surfaced by PR-5 wave-1 Codex review)** — the
  `derive_oauth_redirect_uri` helper in PRs #758 / #759 / #761
  produced `{public_url}/auth/oauth/{provider}/callback` while the
  actual Plane-A router is nested under `/api/v1/` in
  `crates/api/src/domain/mod.rs:170`. In production the IdP would
  have redirected to a 404 (no handler mounted at the un-prefixed
  path). Fixed in PR-5 by adding the `/api/v1` prefix to the
  derivation formula AND updating the spec.md / ADR-0085 / README
  documented examples so the operator-visible redirect_uri matches
  what they need to register with the IdP. No state-row data
  migration needed because no real Plane-A OAuth flow ran on
  affected commits (PR-1..4 implementation gated by
  `ProviderNotConfigured` for any non-configured provider; the
  fix lands before any operator wires real env vars).

### Added

- **`EffectJournal::next_occurrence()` and a node slot cap.**
  `nebula_resource::call::journal::EffectJournal` gains a defaulted
  `next_occurrence()` (`unit/v1/#{next_ordinal:06}`), which the resource
  runtime now takes a unit's occurrence label from; an owner whose units run
  in several positional runs overrides it (the engine labels a stateful
  iteration's units `it{n}/…`). A defaulted `release_occurrence(&str)`
  tells the owner a unit stopped preparing — prepared, refused, or given
  up before reaching it — which the resource runtime now calls once per
  occurrence; the engine waits for it before deciding whether a recorded
  position below a fresh effect was met. A defaulted `admit()` (the
  in-flight ticket, or a refusal) is how the resource runtime now submits a
  unit: the engine admits a stateful node's units only while an iteration
  is open, in one transition with the iteration rollover, and refuses a
  unit submitted between iterations `JournalRefusal::BetweenRuns` (new;
  `between_runs`, `Permanent` / `NotSent`), recording
  `ENGINE:EFFECT_ITERATION_BARRIER`. `JournalRefusal::SlotCapExceeded` (new;
  `slot_cap_exceeded`) refuses a unit `Permanent` / `NotSent`: one node
  attempt prepares at most 10 000 fresh journaled effects — replays of
  recorded positions do not count, so a node whose ledger already holds
  more stays replayable — and the node then fails
  `EffectExecutionError::JournalSlotCapExceeded`
  (`ENGINE:EFFECT_JOURNAL_SLOT_CAP`). New metric labels:
  `nebula_effect_journal_refusals_total{refusal="slot_cap_exceeded"}` (at
  `step="prepare"`), `{step="submit", refusal="between_runs"}` and
  `nebula_effect_journal_verdicts_total{code="slot_cap_exceeded" |
  "iteration_barrier"}`. Additive: no version bump.
- **`JournalRefusal::Superseded` and the effect journal's final ordering
  model.** A recorded journaled effect that changed nothing (only prepared,
  or every call explained not crossed) and that a later applied effect of
  the node is ordered after (a later iteration, or not recorded as
  concurrent with it) is refused `superseded` (`NotSent`, with the failure
  recorded when its unit settled — see the Breaking entry — or `Permanent`
  without one; `nebula_effect_journal_refusals_total{step="prepare",
  refusal="superseded"}`) with no failure of the journal's own, instead of
  halting the node as an occurrence mismatch: a deterministic program that
  handled that failure before replays on. A deferring failure no longer
  masks an unknown outcome: the verdict reads the node's occurrences first
  (bounded) and halts on one. A lower stable-key effect whose
  call crossed without an outcome is recorded unknown instead of being
  granted again after the later one. A position a unit gave up on before its
  ledger prepare answered defers the next fresh effect above it (and the
  barrier past a recorded one) instead of a mismatch, so the retry meets it
  again; only a fresh prepare leaves its position uncertain. A noted
  non-halting failure no longer lets a node failing past a skipped recorded
  effect be routed. A cancellation during an iteration barrier's drain
  cancels the iteration at once. The engine README and the
  `effect_driver::journal` module docs state the invariants (S1–S8). The
  metric's refusal label set grows to ten values (`superseded`,
  `concurrency_limit`), its verdict set to ten (`concurrency_limit`).
  A recorded slot only prepared (or whose calls all stayed before the
  boundary) now counts like any other recorded effect for divergence: a
  fresh prepare above it, an iteration returning `Ok` past it, or a node
  about to succeed without meeting it — and any node that met a later
  position of the family — fails `ENGINE:EFFECT_OCCURRENCE_MISMATCH` with
  nothing sent, instead of silently dropping an effect the program
  intended; a failing node that stopped before it keeps its own failure,
  and a unit of the attempt giving a position up at or below it defers. A
  prepare refused definitively (a mismatch, the slot cap, the concurrency
  limit, an unrecordable contract) resolves its position instead of
  leaving it abandoned, so a later submission is not deferred in place of
  that verdict; a later deferral never displaces a noted terminal failure,
  and a halting one displaces any other. Additive: no version bump.
- **Execution-owned managed-row effects (resource side; engine wiring
  pending).** `nebula_resource::call` gains the author surface
  `EffectOperation` (an `Operation` declaring an `EffectContract`, an
  `EffectRecovery` that must agree with its effect — `Idempotent` with
  `StableKey { window }`, `Write` with `Opaque` — what is `Recorded` of a
  success, its canonical request, and optionally an `IdempotencyKeyPart` and
  an `OccurrenceLabel`) and the owner-derived `IdempotencyKey`, exposed by
  `OperationCx::idempotency_key` and `SessionCx::idempotency_key`. The public
  seam `call::journal::EffectJournal` (with `JournalIntent`, `JournalSlot`,
  `SlotPhase`, `RecordedOutcome`, `CallGrant`, `Crossing`, `CallOutcome`,
  `JournalRefusal`, `InFlight`, `ErrorKindCode`) is what the engine will
  implement over the operation ledger. `Manager::handle_any_journaled` builds
  a handle carrying a journal: `ResourceHandle::submit_effect` and
  `ResourceHandle::session_effect` prepare
  the effect under `unit/v1/{resource_key}/{contract_id}/{label}` before any
  quota, checkout or credential read (a recorded success replays with no
  provider call; a recorded rejection, a digest-only success or an unknown
  outcome fail without one), have every attempt's call granted by the owner
  after the checkout and reads, and record the unit's last call before it
  settles; a plain `submit`/`session` of an effect on such a row is refused
  `Permanent` / `NotSent`. On a library row `submit_effect` runs as `submit`.
  An `OperationError` of kind `OutcomeUnknown` now counts as an unknown
  outcome (span field, `OperationOutcomeUnknown` event). Not SDK-exported yet.

- **The operation ledger is ready for many effects per node.**
  `OperationLedger::read_occurrences(scope, execution_id, node_key)` lists
  every slot one node prepared as `EffectOccurrenceRecord` (occurrence label
  and record), ordered by backend preparation time then label bytes, in all
  three adapters and behind the tenancy decorator. Occurrence labels are
  validated at the port (`EffectOccurrenceKey::validate_label`: 1..=512 bytes
  of visible ASCII) and rejected with `OperationLedgerError::InvalidOccurrence`
  before any durable access. A prepared slot may durably record an opaque,
  secret-free `ProviderIdempotencyKey` (1..=64 base64url bytes) in the same
  transaction, inside the existing protocol record (no migration); it is part
  of the prepare identity, never of the natural key, and is returned on
  `PreparedOperation::provider_key` so a resumed owner reads it back. A retry
  must reuse the key.

- **Actions reach resource handles.** A `#[derive(Action)]` `#[resource]`
  field may hold `ResourceHandle<R>` or `Option<ResourceHandle<R>>`
  (`Lazy<ResourceHandle<R>>` is rejected: resolution checks nothing out; the
  former `ManagedRow` spelling is refused with a hint); the factory resolves
  it synchronously through the new `ActionContextExt::resource_handle_by_id`,
  over the provided
  `nebula_core::accessor::ResourceAccessor::resource_handle_any` seam (the
  default refuses: an accessor serves no rows unless it opts in).
  The engine's `EngineResourceAccessor` serves it with the new read-only
  `Manager::handle_any_read_only` under the node's recorded slot identity; the
  layered accessor fails closed for a key a branch scope holds. The facade's
  units inherit the node's cancellation token — a unit not granted yet
  settles `Cancelled` / `NotSent`, a granted one runs on to its deadline —
  and the execution's remaining `max_duration`
  (`EngineResourceAccessor::with_deadline`) bounds every unit's deadline.
  Accepted through the engine end to end, over encrypted SQLite (F7) and on
  real PostgreSQL (PG9); the SDK perimeter proves the derived field
  (`action_resource_handle`). `#[action(read_only)]` explicitly emits the
  no-effect contract, `ActionEffectContract::ReadOnly` (its serde tag stays
  `"NoExternalEffects"`, so frozen plan records still decode; the former
  `no_external_effects` flag is refused with a hint); omitting it remains
  fail-closed `Undeclared`. The engine-side sealed dispatch trait for
  graph-scoped resource actions is `ResourceActionHandle`.
  Action-scoped rows admit `Effect::Read` only: idempotent/write operations
  and write sessions are refused `NotSent` before provider code because their
  business effects require execution-owner authority. No public ad-hoc
  accessor or SDK testing hook builds a row.
- **Resource handle and sessions.** `Manager::handle` /
  `handle_for_identity` return `nebula_resource::call::ResourceHandle<R>`:
  the managed call facade without a lease. Each attempt of a submitted
  `Operation` books its quota and waits on a FIFO row gate (sized to the
  topology's capacity) with nothing checked out, reads its bound credentials
  outside every lock, then checks out an instance of its own through the
  acquire pipeline's admission and releases it when the attempt ends; a
  checkout that created its instance on a strict row is read again and
  granted under `Manager.admission`. Refusals are unsent and a refused
  checkout returns to the pool. On a pooled provider implementing
  `call::SessionProvider` (`open` / `close` over a `Session<'c>` borrowing
  the instance), `ResourceHandle::session(SessionSpec, body)` runs one
  transaction per unit: the cost is booked once, the unannotated
  higher-ranked body borrows the session (`SessionFuture`, `SessionCx`), and
  `close` commits or rolls back (`SessionEnd`); `SessionClosed::Committed` is
  `Sent`, `RolledBack` `NotSent`, `Unknown` `MaybeSent` with the instance
  destroyed. A `SessionBinding::Connection` session only runs on an instance
  built at the credential slot epoch its unit pinned. New metrics
  `nebula_resource_row_checkouts_total{created}` and
  `nebula_resource_sessions_total{outcome}`, reported in
  `ResourceOpsSnapshot::{row_checkouts, sessions}`. The SDK curates
  `ResourceHandle` and the session vocabulary in
  `nebula_sdk::integration::resource` (not the prelude). The engine accepts
  sessions on real PostgreSQL connections (PG1–PG8, run by the PostgreSQL
  CI job). Interim: `Pooled`-only sessions, the 5-minute unit deadline (no
  `LISTEN` / `NOTIFY` or IMAP `IDLE`); actions reach a row through a
  derived field (see "Actions reach resource handles").
- **HTTP resource adapter in the SDK (feature `resource-http`).**
  `nebula_sdk::integration::resource::http` sends HTTP calls as managed
  units: `HttpConfig` (https, or http for a loopback host; timeouts, byte
  budgets, extra PEM roots; permanent validation errors that never echo the
  URL) and an auth-neutral `HttpTransport` built once in `Provider::create`
  and reused across rotations — no redirects followed, no client retries,
  no proxy, referer or cookies, platform TLS verification. A resource
  implements `HttpApi::authorize`; `Authorize::{bearer, basic,
  api_key_header}` apply the unit's pinned slots last as zeroized, sensitive
  headers (an unbound slot is `CredentialUnavailable { Absent }` and sends
  nothing; an expired OAuth2 token is `Transient`). `Request<M>` is an
  `Operation` whose method marker fixes the `Effect` (`Get`/`Head`/`Options`
  read, `Put`/`Delete` idempotent, `Post`/`Patch` write, `Keyed<_>` with an
  `Idempotency-Key`, `AsWrite<_>`); `send` classifies one attempt (connect
  failure `NotSent`, later failure `MaybeSent`, `429` / `503`+`Retry-After`
  reported and `Exhausted`, `408`/`425`/`5xx` `Transient`, other `4xx`
  `Permanent`), and a unit re-attempts only what cannot apply twice.
  `open_stream` / `open_stream_until` return a `ResponseStream` for chunked
  bodies with backpressure. No `reqwest` or `url` type is public; no URL,
  header value or transport error reaches `Debug`, errors or logs.
- **Streaming units in the managed call facade.** `nebula-resource`
  `call::{StreamOperation, StreamSink, Streaming, ConsumerGone}` and
  `Lease::submit_streaming` run an operation that yields items as one
  ordinary unit, through a bounded buffer; the unit's error follows the
  items once, and a dropped or cancelled consumer ends the operation. The
  SDK re-exports the family in `integration::resource`.
  `ResourceHandle::submit_streaming` runs one on a resource handle: each attempt
  waits for quota and the row gate with nothing checked out, and a consumer
  gone mid-stream releases the attempt's checkout and gate permit.
- **SDK-only credentialed resources.** `integration::resource` re-exports
  `CredentialSlot` and `CredentialGuard`, and `integration::credential` and
  the prelude `BearerTokenCredential`, so a derived credentialed resource
  compiles against `nebula-sdk` alone.
- **Strict per-acquire credential admission.** A `Manager` configured with
  `ManagerConfig::with_credential_observer` makes every credential-bound row
  `CredentialAdmissionProfile::StrictPerAcquire`: each acquire (and each
  explicit or background create) reads its bound credentials' availability
  first, outside every lock, through join-next coalescing (a caller only
  takes a read issued after it arrived; one read per credential lane in
  flight), bounded by the caller's deadline and 2 s; a refresh in flight is
  joined for the credential crate's bounded wait, with re-read pauses
  jittered below their bounds. Under `Manager.admission`
  the acquire then reopens or readmits a slot read usable, suspends a slot
  read blocked, and refuses on any denial. `CredentialUnavailableReason`
  gains `RefreshInFlight`, `Rebinding`, `CheckUnavailable` and `Absent`
  (refusals that do not suspend the row); a credential store outage refuses
  new credentialed work (`CheckUnavailable`) and never trips the recovery
  gate. The profile (`Unbound`, `StrictPerAcquire`, `InterimRowGate`) is
  reported by `ResourceHealthSnapshot::credential_admission` and
  `ManagedResourceView::credential_admission_profile()`, and is not
  re-exported through the SDK. A strict manager refuses to register a row
  whose declared slot lacks the projection port. New metrics:
  `nebula_resource_credential_admission_reads_total{outcome}`,
  `…_joined_total`, `…_read_duration_seconds`, `…_denied_total{reason}`.
  `nebula-credential` adds `CredentialSlotResolver::into_availability_observer`
  (an owned observer) and makes the refresh join bounds (`REFRESH_JOIN_WAIT`,
  `REFRESH_JOIN_FIRST_PAUSE`, `REFRESH_JOIN_MAX_PAUSE`,
  `REFRESH_BUSY_RETRY_AFTER`) public. Without an observer, credential-bound
  rows stay on the interim row gate with a one-time warning; the default
  becomes strict before the API freeze.

- **Managed call facade.** `ResourceGuard::into_lease` turns a lease into
  `nebula_resource::call::Lease<R>` (no `Deref`): each provider call is an
  `Operation` submitted as a lazy, runtime-owned `Submission`, and
  `OperationCx::attempt(Cost)` admits, books and grants one provider `Attempt`
  against the lease (budget, lease admission, quota at the attempt's cost
  raced against the lease closing and `Submission::cancel`, final admission).
  Each attempt settles a `SentState`; a failed unit's `OperationError` decides retry
  safety from the unit's sent state and the operation's `Effect`
  (`Read` / `Idempotent` / `Write`). New `ErrorKind::OutcomeUnknown`
  (`RESOURCE:OUTCOME_UNKNOWN`, never retried) is what a retry-unsafe unit
  becomes as a resource `Error`, with `ResourceEvent::OperationOutcomeUnknown`.
  `PinSlots` (hidden from the rendered docs) pins credential slots once per
  unit, read through `Attempt::credentials`; `#[derive(Resource)]` emits it
  (with a generated `<Name>PinnedSlots` for credentialed structs), as does
  `no_credential_slots!`. A row used this way reports
  `RateLimitProfile::PerAttempt`, and its acquires only honour pauses.
  Metrics: `nebula_resource_call_attempts_total{outcome}` and
  `nebula_resource_call_units_settled_total{sent}`; a `nebula.resource.unit`
  span per unit. `nebula-action` converts `OperationError` into `ActionError`
  (backoff hint kept, unknown outcome fatal). The SDK re-exports the facade
  from `integration::resource`, not the prelude: it is not frozen. Interim
  defaults (5-minute unit deadline cap, one unit per exclusive lease and 64
  per shared one, no refund on cancel) are listed in the resource README.

- **Strict per-attempt credential admission for managed calls.** On a
  manager with a credential availability observer, every `OperationCx::attempt` on
  a credential-bound row reads the bound credentials' availability after
  the attempt's quota wait — outside every lock, join-next shared with
  acquires, raced against the lease closing and `Submission::cancel` — and is
  registered under `Manager.admission`: taint and shutdown re-checked, the
  reading applied to the row (a block suspends it and closes its leases, an
  outage refuses `CheckUnavailable` without changing it, uninstalled
  material refuses `Rebinding`), and the unit's credential pin verified
  current before the grant. A later attempt whose pin a rotation superseded
  is refused `CredentialUnavailable { Rebinding }`, unsent; the unit's
  settled outcome decides the retry. Interim managers and slot-less rows read
  nothing. A strict row serving a facade reports the new
  `CredentialAdmissionProfile::StrictPerAttempt` (`strict_per_attempt`).

- **Resource rows report how their rate limit is enforced.**
  `nebula_resource::RateLimitProfile` names it: `PausesOnly` (no rate),
  `PerAcquire` (one permit per lease) or `InterimPerClosure` (a client wrapped
  with `ResourceLimiter::wrap`: one permit per `Limited::run*` closure).
  `ResourceLimiter::profile`, `ResourceHealthSnapshot::rate_limit_profile` and
  `ManagedResourceView::rate_limit_profile()` report it in process; the profile
  is observed, so a lazily created row reports its pre-wrap profile until the
  first create. Only `InterimPerClosure` is interim: the `Limited` closure
  family and `unlimited` are replaced by the managed call facade, and are
  documented as interim surface. The resource README carries the profile
  support matrix. `RateLimitProfile` is not re-exported through the SDK.

- **SDK public-API snapshots.** `crates/sdk/tests/public_api_snapshot.rs`
  records every public `nebula_sdk` path and the signatures of every resource
  item the SDK re-exports, tagging interim surface, so surface changes show up
  as a reviewed `.snap` diff (`task sdk:api:check`, `task sdk:api:bless`). It
  is review visibility, not a SemVer freeze.

- **Resource leases observe a closing notice.** Every acquire is admitted under
  its row's admission generation; `ResourceGuard::closing()` returns a
  `LeaseClosing` (`is_closing`, `closed`, `into_closed`; re-exported from
  `nebula_sdk::integration::resource`) that fires on credential taint/revoke,
  row removal, and manager shutdown (a graceful one when its drain starts), and
  never on a config reload, a credential refresh, or a same-identity
  replacement. The notice is cooperative: it stops no work and revokes no
  borrow, and the guard is released normally.

- **Credential-bound resource rows suspend while their credential denies use.**
  A credential that needs reauthentication, or that a revoke in flight or an
  unreconciled operation blocks, without changing its material now suspends
  every bound row: acquires, `until_accepting` and `Limited` waits fail with
  the new retryable `ErrorKind::CredentialUnavailable { reason }`
  (`CredentialUnavailableReason::{ReauthRequired, OperationBlocked}`; it never
  trips the recovery gate), every lease admitted since the previous suspension
  observes `closing`, nothing is built or health-probed, and idle and retained
  owners are kept. The row reopens without a rebuild when the same material is
  usable again at a newer use revision; a newer material installs and reopens
  through the ordinary refresh path; a taint always wins. `Manager` gains
  `suspend_credential_row(.., observed: Option<CredentialObservedAt>)`,
  `reopen_credential_row(.., ticket, observed: CredentialObservedAt)` and
  `credential_gate_ticket` (`CredentialGateTicket`, `CredentialObservedAt`,
  `CredentialSuspendOutcome`, `CredentialReopenOutcome`), `ResourceEvent`
  gains `CredentialSuspended` / `CredentialReopened`, and the health snapshot
  and `ManagedResourceView` report `CredentialSuspension`. Engine activation
  suspends (instead of retiring) a stored row whose credential is blocked and
  reopens it on the next activation that finds it usable; the worker status
  reports a suspended row as not accepting. The rotation fan-out re-observes
  bound rows on its scan and on `CredentialEvent::ReauthRequired`.
  `nebula-credential` adds `CredentialAvailabilityObserver`: one secret-free
  operational-head read, no decryption, implemented by
  `CredentialProjectionRuntime` and `CredentialService` and reachable through
  the defaulted `CredentialSlotResolver::as_availability_observer`; its
  `CredentialAvailabilityObservation` carries the use revision
  (`admission_epoch()`) of an `Open` status. It also re-exports
  `CredentialOperationKind`. On an interim manager suspension is cooperative
  and lands at the next activation or fan-out scan (30 s); a strict manager
  reads availability before every acquire (see "Strict per-acquire credential
  admission" below).

  Every consumer honours the credential **use revision** (admission epoch):
  observations are ordered by `(material_epoch, admission_epoch)`. A
  reauthentication read at one revision is only cleared by a newer one (a
  lagging `Available` read at the same revision is `StaleObservation`), an
  operation block read without a revision reopens at the revision the row
  admitted, and a late read older than what the row admitted is ignored. A
  higher revision at the installed material on an admitting row — a denial
  interval nobody observed, such as an abandoned revoke claim — answers
  `CredentialReopenOutcome::Readmitted`: new work is admitted under a fresh
  admission generation, leases admitted before stay open and nothing is
  rebuilt (logged, no new `ResourceEvent`). Engine activation tracks bound
  credentials at `(material_epoch, admission_epoch)`, so a credential display
  rename no longer registers the stored row again.

- **Per-resource rate limits, shared across workers.** `nebula-resilience`
  gains a GCRA limiter over a `LimitStore` contract (`reserve` with
  `ReserveRequest::not_before`, `penalize`, `cancel`, `penalty`), with the
  in-process `MemoryLimitStore` and a `conformance` test kit;
  `nebula-storage` implements it on PostgreSQL (`PgLimitStore`, migration
  0060). In `nebula-resource`, providers declare a `ResiliencePolicy` (rate,
  per-key limits with `keyed`, `account_credential` slots, the `LimitScope`,
  what stored rows may `overrides`, `max_penalty`); rows override within it.
  Every row gets a `ResourceLimiter` (`ResourceGuard::limits()`,
  `ResourceContext::limits()`): `wrap` turns a client into a `Limited` one
  whose calls book one permit each and pause on a provider's "slow down"
  recognised by a `Throttle` (`Verdict`, `on_error`, `NoThrottle`,
  `retry_after_from_header`). `ManagerConfig::with_shared_limit_store` makes
  cluster-scoped limits shared by every worker. The SDK re-exports these.
  Stored resources activate per execution with their operator settings,
  follow credential changes, retire when deleted, and publish their runtime
  status per worker. With the `rotation` feature and a live fan-out driver,
  a credential-bound row registers rotation-bound and its activation returns
  once the fan-out has reread the credentials and the row accepts acquires
  (`Manager::until_accepting`); without a live driver the row opts out of
  rotation and activation's own credential re-check keeps it current. A row
  that does not accept acquires yet builds no instances: warmup waits for
  the maintenance refill. The API refuses a resource row whose credential
  bindings name an undeclared slot, leave a required slot unbound or are not
  credential ids (`ResourceActivatorRegistry::validate_credential_bindings`),
  and pool settings refuse a `maintenance_interval_ms` above
  `MAX_MAINTENANCE_INTERVAL` (one day), the longest period the maintenance
  timer can be armed with.
- **Bounded shutdown drains, and rate limiters that actually share.**
  `nebula-api` gains `ShutdownGate`, which wraps a router in
  `nebula_resilience::Gate`: new requests get 503 once closing, `/health` and
  `/ready` stay admitted, and `apps/server` drains within a 10s budget instead
  of waiting on in-flight requests without a bound. `apps/worker` gets the
  same treatment (20s, `WorkerRunError::ShutdownTimedOut`). `WorkflowEngine`
  now keeps one `TokenBucket` per action key for its whole lifetime —
  previously a fresh bucket was built per node dispatch, so retries and
  sibling nodes each drew a full quota — and an unrepresentable
  `rate_limit` policy is a typed `ENGINE:RATE_LIMIT_POLICY` setup refusal
  instead of a silently dropped limit.
- **Credential reconciliation command.** A poisoned refresh claim (an expired
  in-flight row the claim store answers as outcome-unknown) is now resolvable
  through `CredentialController::reconcile` over the HTTP route, gated by the
  new `credentials:reconcile` permission. The operator decision and evidence
  note are recorded on the sentinel incident; the `(evidence digest, decision)`
  pair is the recommit identity, so an identical recommit is an idempotent
  no-op and a conflicting observation is refused. The response and the 409
  problem-details expose the evidence digest, so a client that lost its
  acknowledgement can confirm what is on record. The claim store's `release`
  now refuses (`ReleaseRefused`) while an unresolved incident is on record.
- **Durable runtime authority.** Exact bundle, plan, and flavor identity now
  governs the whole execution lifecycle rather than being merely recorded. A
  workflow activation binds a compiled executable plan to a compatible frozen
  worker flavor; start materialization creates the execution aggregate, its
  contract bundle, its live revision references and the durable `Start` command
  in one execution-owner transaction, so a lost-ack retry converges on the
  original receipt and a differing fingerprint is refused with no durable
  delta. Start, Resume, Restart, recovery and job dispatch load only the pinned
  pair — there is no reachable latest-revision or implicit-recompile fallback.
  `ExecutionTurnHandoff` ends the dispatch claim and accepts the turn under the
  aggregate fence in the same transaction, so an action's duration can no
  longer extend a queue claim, and durable checkpoints restore state and output
  across a reconnect. Effecting actions run under a durably minted
  `OperationId`, re-validated by the outcome ledger on every use: prepare is
  acknowledged before an adapter can observe the identity, stable-key recovery
  is bounded and capability-gated, reconciliation is read-only, and exhausted
  guarantees converge to a durable `OutcomeUnknown`. Five new paired migrations
  (0046–0050) carry the schema on SQLite and PostgreSQL.

- **Provenance-bound runtime-authority evidence.** The required CI jobs emit raw
  behaviour observations that `cargo xtask north-star-gates
  build-runtime-authority-bundle` assembles into an immutable artifact tree
  bound to the runner's own identity, and `verify-runtime-authority`
  recomputes the semantic policy over it. The verifier refuses a bundle naming
  a revision, repository or run other than the one it is itself running, and
  accepts only the job that actually produces the bundle as an artifact's
  source — membership in a gate's `required_ci` set is not a producer claim.
  Checked-in gate state remains a conservative baseline. Complete provenance
  and semantic verification derives `partial` for each verified gate; runtime
  evidence alone cannot emit release-level `passed`. A failed verification
  emits no effective-state result. The obsolete `TriggerDedupInbox` materialization port
  was removed, leaving `StartAcceptanceStore` as the only API that may create an
  execution, reserve a trigger key, retain exact revision references, persist
  the contract bundle, and enqueue `Start` in one transaction.

- **Authenticated credential command boundary.** API handlers now submit a
  middleware-created `AuthenticatedPrincipal`, resolved tenant `Scope`, and
  public intent through the object-safe `CredentialCommandGateway`. The
  apps-owned trust bridge invokes a credential-owned `CredentialController`,
  which obtains exactly one `CredentialTenantAuthority` decision before
  deriving an owner partition and consuming a private one-use command. The
  first-party authority revalidates the command permission from one consistent
  membership-role snapshot after verifying workspace existence and parentage
  through the canonical `WorkspaceResolver`. An unwired or unreachable
  directory/membership source fails unavailable; a valid snapshot without
  organization membership denies the command. The default server deliberately
  leaves both policy ports unwired, so tenant routes remain 503 until the K4
  supported composition path lands.
- **Object-safe owner-bound credential persistence.** `nebula-storage-port`
  now owns `CredentialPersistence` and its port-local owner/selector/row/error
  DTOs. SQLite, PostgreSQL, the internal in-memory reference adapter, and
  audit/encryption/cache decorators implement that one contract. Conformance
  covers wrong-owner indistinguishability and metadata-owner spoof rejection;
  live PostgreSQL execution remains a release gate.
- **SDK-only external perimeter proof.** Downstream fixtures with exactly one
  Nebula dependency (`nebula-sdk`, including a renamed package import) compile
  `ActionMetadataDraft`, the typed `Action::Input`/`Output` contract,
  `simple_action!`, `WorkflowBuilder`, credential `TestResult`, manual resource
  providers/custom topologies, and representative Action, Credential, Plugin,
  Resource, Schema, and Validator derives. Forty-six missing-name probes assert
  precise diagnostics for internal metadata/value proofs, authority,
  owner-selector, persistence, runtime-constructor, and unscoped-resolver
  access, including resource manager/factory/register/slot-identity paths under
  `__private`; a separate private-field probe proves the SDK-owned resource
  contribution bridge remains opaque. Another compile-pass fixture proves the
  derives also resolve explicitly renamed leaf-crate dependencies.
- **Structured secret-safe credential validation.** The credential service
  preserves a non-empty report of RFC 6901 path + stable-code issues through the
  controller/gateway, while discarding validator/provider messages, params,
  values, and sources. `FieldPath::as_str` exposes the canonical pointer;
  the API owns static value-free copy.
- **Plane-A OAuth composition seam** — `OAuthIdentityRuntime` and the opaque,
  secret-free `OAuthRuntimeBuildError` are re-exported from `nebula-api` for
  composition roots. `OAuthIdentityRuntime::from_config` returns
  `Result<Option<_>, _>`: an empty provider set creates no HTTP client, while a
  declared set creates one runtime for the selected Memory/Postgres backend.
  These are technical server-wiring exports; `nebula-sdk` remains the sole
  supported, branded Rust surface.
- **Library-first hardening pass** — `[package.metadata.docs.rs]
  all-features = true` on 15 feature-gated crates so docs.rs renders the
  complete API; a CI `feature-hygiene` job (`cargo hack --each-feature`, wired
  into the required-jobs gate) plus a `task features` target enforcing that
  each optional feature builds in isolation — per-feature + `--no-default-features`
  + all-default across every workspace member (the standalone-crate / modularity
  promise); and runnable crate-level Quick Start examples on `nebula-credential`
  (zeroizing-secret invariant) and `nebula-resource` (typed retry-classified
  errors).
- **Plane-A OAuth identity providers from operator secrets (ROADMAP
  §M3.1)** — the 1.0 surface contains exactly two reviewed profiles:
  canonical Google OIDC and GitHub.com. Operators supply only
  `API_AUTH_OAUTH_{GOOGLE,GITHUB}_{CLIENT_ID,CLIENT_SECRET}`; endpoints,
  scopes, token-auth policy, and JWKS are runtime-owned and cannot be
  overridden by environment. Microsoft, generic OIDC, GitHub Enterprise
  Server, and operator-supplied JWKS remain parked and fail boot through a
  secret-free configuration error. PostgreSQL and Memory both implement the
  staged callback: atomically consume state, perform provider egress without
  database locks, then atomically finalize local identity state. Migration
  `0029_external_identities.sql` adds the authoritative
  `(provider, subject) -> user_id` link with `ON DELETE CASCADE`.
- **OAuth MFA completion is challenge-based.** An existing linked user with
  MFA enabled receives `202 Accepted` plus an opaque, single-use challenge;
  the callback creates neither a session nor session/CSRF cookies. The
  finalizer records the MFA-required outcome and challenge atomically with its
  identity decision, and `POST /api/v1/auth/login/mfa` consumes the challenge
  to complete login and mint the session.

### Deprecated

- **The `Limited` closure family is deprecated since 0.21.0** in favour of
  the managed call facade: `ResourceLimiter::wrap`, `Limited` (`run`,
  `run_until`, `run_for`, `run_for_until`, `unlimited`) and `LimitedError`.
  Migrate each call to an `Operation` on `ResourceGuard::into_lease`: `run`
  becomes `OperationCx::attempt(Cost::ONE)`, `run_for` becomes `Cost::keyed`,
  `run_until` becomes `Submission::with_deadline`, a `Throttle` becomes
  `Attempt::report(Verdict)`, and `unlimited` has no replacement by design.
  They still work and stay re-exported by the SDK until their removal before
  the API freeze; the resource README carries the migration table.

### Breaking

- The workspace advances from `0.1` to `0.2`. Durable runtime ports now require
  exact revision and fencing data: implementers of `JobDispatchQueue` and
  `ControlQueue` must accept the worker-flavor selector, and execution owners
  must use `ExecutionTurnHandoff` for atomic claim-to-turn transfer.
- `StartAcceptanceStore` now accepts a complete `MaterializedStart` and returns
  `StartMaterialization`; process-wide reservation eviction moved to the
  separate `StartReservationMaintenance` capability. Composition roots must
  wire both capabilities explicitly.
- The operation ledger replaces direct outcome writes with the finite
  `prepare` / `read_occurrence` / `advance` protocol and separates privileged
  `OperationLedgerAdjudicator`. Effect policy, operation identities, records,
  and outcomes use validated constructors and accessors instead of public
  fields.
- `Orchestrator::new` now takes `WorkerFlavorContext` in place of
  `Vec<PluginKey>`, binding job claims and execution handoff to one exact
  worker-flavor revision.

### Security

- Update the locked TLS stack to `rustls 0.23.45`, including its required
  `aws-lc-rs`, `aws-lc-sys`, and `rustls-webpki` updates, to resolve
  [RUSTSEC-2026-0285](https://github.com/rustls/rustls/security/advisories/GHSA-2mjx-qc3c-rqvc).
- **(breaking) Credential owner authority is selector-bound.** At the
  port/application boundary, persistence
  operations require a mandatory `(owner, credential_id)` selector (or owner
  for list); CAS includes both plus expected version, owner is never updated,
  and wrong-owner access is indistinguishable from absence. The former
  metadata-keyed scope decorator, optional/global owner convention, and
  caller-created scope resolver are removed rather than aliased. The historical
  SQLite/PostgreSQL columns remain nullable until the K2 upgrade migration;
  `NULL` never grants administrator or global authority.
- **(breaking) Credential connectivity tests require write authority.**
  `POST .../credentials/{cred}/test` now consistently requires
  `credentials:write` in the HTTP access kernel, OpenAPI contract, and the
  credential command authority. Testing sends stored authority to an external
  provider and is therefore not treated as a metadata read.
- **Credential persistence diagnostics are secret-safe.** Secret-bearing port
  rows redact state, display names, and metadata contents; dynamic backend and
  audit failure details no longer render through `Display`/`Debug` or get
  forwarded into credential-service errors.
- **(breaking) Re-authentication reasons are payload-free.**
  `ReauthReason::{ProviderRejected,MissingRefreshMaterial}` no longer accept a
  provider/local `detail: String`; lifecycle events, errors, metrics, and logs
  carry only closed reason codes. Provider response text can therefore never
  enter the event bus or `Debug` through this type.
- **(breaking) Plane-A session and TOTP authorities are hardened at rest.**
  PostgreSQL sessions now store only a domain-separated SHA-256 digest of the
  256-bit cookie token; migration `0038` intentionally invalidates existing
  sessions. Active and pending TOTP seeds use versioned AES-256-GCM envelopes
  with distinct user/purpose-bound AAD, and promotion decrypts/re-seals rather
  than copying ciphertext. Credential and identity encryption consume one
  atomic `KeyProvider` snapshot, preventing key-id/key-generation races.
  Startup performs bounded, advisory-lock-serialized, crash-resumable live-row
  conversion and fails closed on tamper, unknown keys, or malformed legacy
  seeds. This conversion is not historical erasure: operators must quarantine
  or expire pre-migration backups/WAL/snapshots/replicas, retain old keys until
  every dependent backup expires, or invalidate and re-enroll MFA in strict
  deployments.

- **MFA re-enrollment no longer weakens an active factor.** Starting enrollment
  now writes a separate, ten-minute candidate and leaves the active secret
  envelope / `mfa_enabled` untouched. Confirmation verifies that candidate and promotes it
  through a storage-owned atomic consume-and-install operation; expiry, replay,
  replacement, and concurrent confirmation fail closed. Both enrollment routes
  require a CSRF-protected host-bound session created by primary authentication
  within the previous ten minutes; PAT, JWT, and API-key authority is denied.
- **Secret-bearing HTTP responses have a route-level no-store boundary.** Every
  response, including errors, from the auth and MFA routers, PAT and service-
  account creation, webhook registration, and interactive credential
  resolution now overwrites weaker inner cache policy with
  `Cache-Control: no-store`, `Pragma: no-cache`, and
  `Referrer-Policy: no-referrer`. This defense is independent of the
  idempotency replay allow-list, so adding a handler branch cannot silently
  make one-time authority cacheable.
- **(breaking, security) Webhook provider configuration is no longer an
  authority side channel.** The selected trusted factory now validates its
  complete provider configuration before registration mints a credential or
  writes a trigger/activation row; the default is fail-closed. The built-in
  Generic, Slack, and Stripe factories reject every unsupported non-empty
  `provider_config`, so arbitrary JSON is neither silently ignored nor retained
  in a soft-deleted failure tombstone, and legacy Generic `challenge_token`
  JSON fails closed. Trusted Rust composition can still set a Generic challenge
  through `GenericWebhookAction::with_challenge_token`; its authority now uses
  one shared zeroizing allocation with redacted diagnostics rather than
  cloneable plaintext strings.
- **Plane-A OAuth egress is fixed and connect-time guarded.** One opaque runtime
  now owns the fixed provider profiles, a rustls HTTPS-only client, DNS
  admission, redirects/retries/proxy prohibition, outbound concurrency, and a
  30-second per-operation network deadline; every callback egress stage reuses
  its one original deadline. Google discovery uses a singleflight/cache.
  Literal IPs and all
  DNS answers must be globally routable, and reqwest receives only the exact
  validated addresses. Provider bodies are capped at 256 KiB in zeroizing
  buffers; access tokens remain inside a one-shot opaque capability. Raw
  provider errors cannot cross the fixed RFC 9457 boundary.
- **Plane-A token-endpoint authentication is explicit and singular.** GitHub.com
  uses its fixed `client_secret_post` profile. Google prefers discovered
  `client_secret_basic`, falls back to `client_secret_post`, applies the OIDC
  Basic default when metadata omits the field, and rejects unsupported-only
  metadata. Basic authentication form-encodes each credential component before
  joining with `:` and Base64 encoding. A token request never carries client
  credentials in both the Authorization header and form body.
- **Google ID-token claims are validated on the direct-TLS path.** Google
  requires an ID token and validates its compact shape, RS256 header, pinned
  issuer, exact audience/`azp`, bounded `exp`/`iat`, nonce, `at_hash`, and subject
  equality with userinfo. Local cryptographic signature verification against
  provider JWKS remains deferred: the discovered JWKS URL is policy-validated
  but not fetched, and signature bytes receive syntax/size validation only.
- **OAuth callback traces are query-free.** HTTP request spans record method and
  the matched route template (or fixed `<unmatched>` marker), preserve inbound
  W3C parent context, and never record the raw URI containing one-time `code`
  and `state` values.
- **(breaking, security) Plane-A state is browser-bound.** OAuth start now sets
  a per-flow `Secure; HttpOnly; SameSite=Lax; Path=/` `__Host-` transaction
  cookie, and callback requires its exact version/provider/state binding before
  backend state consumption or provider egress. Accepted bindings are cleared
  on every terminal backend outcome; missing, duplicate, or swapped cookies
  return a fixed 401 without consuming the flow. A request carrying eight
  Nebula OAuth transaction-cookie names is rejected with 429 before state
  creation; this is a request-local cookie bound, not a globally atomic browser
  quota. Independently, each process or PostgreSQL deployment admits at most
  10,000 live OAuth state rows globally. A full or contended admission gate
  fails closed with 429 and does not mint state. Start and
  callback must use the `API_PUBLIC_URL` authority, so reverse proxies must
  preserve the public `Host`. Non-browser clients must migrate to a cookie jar
  that carries the matching start `Set-Cookie` into callback.
- **Provider-error callbacks are terminal without egress.** A bounded callback
  with exactly one `error` (and no `code`) must still pass authority, state, and
  browser-cookie binding. The backend consumes the matching state atomically,
  clears the accepted transaction cookie, performs no token/userinfo request,
  and returns a fixed 401 without surfacing provider text.
- **Verified-email absence is distinct from upstream failure.** After a valid
  provider identity is established, a first-link flow with no policy-acceptable
  verified email returns `EmailNotVerified` (403) and writes no link/session.
  Network failures, non-success provider responses, and malformed identity
  payloads remain the fixed upstream-failure lane (502).
- **OAuth email possession never auto-links accounts.** An existing
  `(provider, subject)` link is authoritative. A first login may create a new
  account only for an unused verified email; collision with an existing local
  account rolls back with `AccountLinkRequired` (409), creates no session, and
  requires a separate authenticated linking flow.
- **(breaking, security) Credential test contracts are payload-free.** Provider
  adapters must replace `TestResult::Failed { reason: String }` with
  `TestResult::Failed { code: TestFailureCode }`; raw provider text must be
  discarded locally. SDK consumers import both types from
  `nebula_sdk::integration::credential::{TestFailureCode, TestResult}`.
  `CredentialService::test` now returns `TestResult` directly and `TestReport`
  is removed. HTTP v1 clients must migrate from the former boolean response to
  the tagged `status` response: `success` carries `message`/`tested_at`, while
  `failed` additionally requires the frozen `CredentialTestFailureCodeV1`.
  Platform-owned messages never interpolate adapter errors; future core
  classifications map to wire code `other`.

### Changed

- **Stateful `Journaled` actions get journaled resource effects, per
  iteration.** On a durable turn the engine now runs a frozen stateful
  `Journaled` action under its node attempt's `NodeEffectJournal` too
  (`JournalShape::Iterated` is journaled; the "stateful effects are
  journaled per iteration in a later release" refusal is gone — a stateful
  action without execution stores still reports "journaled effects need
  execution stores"). Its effects are labelled `it{n}/unit/v1/#{k:06}` (`n`
  the iteration in decimal without leading zeros, 0 to 9999; `k` restarting
  per iteration; stateless labels stay `unit/v1/#{k:06}`). Every node
  attempt replays the iterations from iteration 0: a journaled stateful
  action takes no checkpoint sink (the runtime refuses both together). The
  runtime keeps a barrier around every iteration: it starts only with no
  unit of the node in flight, and after it returned (`Ok` or `Err`) its
  units drain within the node drain limit; the loop stops
  (`RuntimeError::EffectJournal`, new, which the engine replaces with the
  journal's verdict) when the journal holds a failure — an unknown outcome
  of the iteration (even one the action swallowed), an occurrence mismatch,
  a deferring ledger or lease failure, an effect an earlier attempt recorded
  in a succeeding iteration (or before it) that this attempt never met — or
  a unit is in flight at the barrier
  (`EffectExecutionError::IterationUnitsOutstanding`, new,
  `ENGINE:EFFECT_ITERATION_BARRIER`; when the unit outlived the drain the
  journal closes, and if it had been granted a call the verdict records the
  call as ambiguous and the node fails `ENGINE:EFFECT_OUTCOME_UNKNOWN`
  instead). Units are admitted only while an iteration is open, in one
  transition with the rollover; one submitted between iterations is refused
  unsent and recorded the same way; every journaled node (stateless too)
  closes admission when its conclusion begins, so a detached task's later
  submission is refused unsent and the drain waits for a fixed set; a node
  cancelled mid-iteration or during
  the delay between iterations ends the iteration at once, so a later
  detached submission is refused closed (the node stays cancelled) and
  the conclusion does not wait for it. Effects keep their order within a
  family: a fresh slot above a position whose ledger prepare never answered
  in the same attempt (cancelled or past its deadline mid-call, or the
  acknowledgement lost — its row may exist) is refused as a deferring
  `AcknowledgementUnknown` with nothing sent, and a recorded slot that
  changed nothing yet is refused as an occurrence mismatch when an earlier
  attempt recorded an effect that may have been applied (a success, or a
  call that may have crossed with no recorded outcome — a definitive
  rejection applied nothing and orders nothing) at a higher position of
  its family that the program ran after it — in a later iteration, or one
  that does not list it as concurrent. Each fresh slot records, at its
  first prepare, the exact lower positions of its iteration whose unit was
  still open (handed out and not yet settled). Units awaited together are
  concurrent, so a recovery replays the unsettled one under its recorded
  provider key (at least once) instead of halting; a slot recorded without
  the list (by the journal before this rule) orders nothing, so an upgraded
  node recovers as before. Fresh prepares of a family run in position
  order — a higher slot is never written while a lower prepare may or may
  not have written its row — while provider calls stay concurrent. A
  replay that has not reached its frontier —
  an earlier attempt recorded an effect in a later iteration — skips the
  `Continue` delays it already waited once; from the frontier on every
  delay is honoured (an iteration that recorded no effect cannot tell, so
  the delay before it is waited again). A barrier that reads the node's
  occurrences does so within what is left of the drain limit (at least
  5 s) and defers the node when the ledger does not answer. One verdict per
  node attempt still decides the node. Positions
  order by `(iteration, ordinal)`, and a fresh slot — stateless or
  stateful — is refused as a mismatch with nothing written or sent when it
  lies below a recorded position of its family, above a recorded one the
  attempt has not met (passed by on another path, or taken by a unit that
  gave up before reaching the journal — previously such a slot was
  prepared under a new provider key and the effect could be sent twice),
  or when an earlier attempt recorded labels of the other family (flat
  versus `it{n}/`); labels are parsed strictly. **Determinism contract**
  (documented on `StatefulAction`): a replayed iteration must submit the
  same effects in the same order; inputs a replay does not reproduce
  diverge and halt the node `ENGINE:EFFECT_OCCURRENCE_MISMATCH` before any
  recorded effect is sent again.
  `JournalProtocol::V1` is unchanged. Additive: no version bump.
- **A refused write through a non-journaled action's resource handle says
  why.** Only stateless `Journaled` actions run under a node effect journal.
  A `Journaled` action of another kind keeps read-only handles (reads run,
  writes are refused `Permanent` / `NotSent` before any provider call), and
  the refusal now names the reason: "control actions decide flow and must
  not cause effects; move effects to a stateless action", "stateful effects
  are journaled per iteration in a later release", "agent effects are not
  journaled; the agent profile is planned", or "effects of this action kind
  are not journaled" (stream and others). The kind's reason takes
  precedence over "journaled effects need execution stores", which a
  stateless action without execution stores still reports. `ReadOnly`
  control actions (the built-in If, Switch, Filter) are unchanged. A
  crate-private `JournalShape` (`Flat` / `Iterated` / `None`) maps each kind
  to how it is journaled. Additive: no version bump.
- **Stateless `Journaled` actions get journaled resource effects.** On a
  durable turn (operation ledger and execution fence present), the engine
  runs a frozen, stateless `Journaled` action under one `NodeEffectJournal`
  per node attempt, and its resource handles drive every `Idempotent` /
  `Write` unit through it: each effect is one operation-ledger slot under the
  natural key `(scope, execution, node, occurrence)`, prepared lazily (no
  ledger write until the first effect; reads are never prepared; concluding
  always reads the node's occurrences once, since a crash before an attempt
  was recorded leaves the next one at the same generation), granted per
  provider call and settled or explained. A grant carries what is left of the
  ledger's window for the call (`CallGrant::with_budget` / `budget`, new):
  the resource runtime shrinks the unit's deadline to it, so no call starts
  after a stable key's deduplication window, and a grant with nothing left is
  withheld. A slot's contract identity binds the destination — resource key,
  credential slot identity and the row's configuration fingerprint
  (`JournalIntent::config_fingerprint`, new) — and `RECORD_OUTPUT`; a reload
  between a unit's submit and its grant refuses the attempt unsent.
  Occurrences are positional, `unit/v1/#{n:06}`, one sequence for all of
  a node attempt's effect units — every resource, operations and sessions
  (`EffectJournal::next_ordinal()` takes no arguments; the resource key and
  unit kind join the operation in the contract identity, so effects of
  different resources or kinds reordered also fail as a mismatch) — in
  the order units start preparing:
  the ordinal is taken by a unit's first poll, not at submit, so a
  submission dropped unpolled takes no position and cannot shift later
  effects onto unrecorded ones. Units prepared in another order, or an
  effect added or removed before recorded ones, meet other intents' slots
  and fail as a mismatch (identical intents are interchangeable); before
  its first prepare the journal reads the node's earlier occurrences once
  and refuses a fresh slot at a position an earlier attempt left empty
  below one it recorded. The operation key and version are
  bound by the contract identity, not the occurrence, so a redeploy that
  changes the operation at a recorded position without an action version
  bump fails `ENGINE:EFFECT_OCCURRENCE_MISMATCH` with nothing sent instead of
  preparing a fresh slot that would send the effect again under another
  provider key (the run-part provider keys, which frame the occurrence,
  differ from the earlier unreleased format). Occurrences restart per node
  attempt, so a retry or resume replays a settled effect's recorded output
  with no provider call, refuses an unknown one and re-grants a retryable
  failure within `Operation::max_attempts`; the `it{n}/` occurrence prefix is
  reserved for stateful iterations. The provider receives the key recorded at
  prepare, `base64url(SHA-256(...))` over the tenant, resource, operation,
  version and the developer key part (or execution, node and occurrence) —
  never an attempt number. The journal's verdict overrides the node's
  result on every exit — after the action returns and on each exit before
  it runs (cancellation, input resolution, credential refresh, rate limit),
  so an earlier dispatch's unknown call is never reported as a retryable
  failure: any slot whose call may have crossed without a recorded outcome
  (unknown, outstanding, ambiguous, or held past the drain limit by a stuck
  unit) fails the node `ENGINE:EFFECT_OUTCOME_UNKNOWN` (even when the action
  swallowed the unit's error), a changed request, binding, configuration or
  recording policy under a recorded occurrence fails it with the new
  `ENGINE:EFFECT_OCCURRENCE_MISMATCH` (`EffectExecutionError::OccurrenceMismatch`,
  plus `JournalOutcomeUnknown`) — as does a node about to succeed although
  an earlier attempt recorded an effect (settled, or a call that crossed)
  this attempt never met again —; these verdicts, a remote effect's
  unknown outcome and unreadable effect evidence
  (`EffectExecutionError::halts_execution`, new) take no error strategy:
  the node fails and the execution stops even under `IgnoreErrors` or
  `ContinueOnError`, and no OnError edge is routed. A node that fails before
  meeting such an earlier effect again keeps its own error, wrapped in the
  new `EngineError::SkippedJournaledEffect`: its retry policy may
  re-dispatch it (the retry replays the effect), but a final failure halts
  the execution the same way; and a lost lease (or a final occurrence
  read that does not answer within the verdict budget, at least 5 s)
  releases the turn without
  finalizing. Raw leases stay refused; only handle-routed effects are
  journaled (lease-facade units and raw egress are outside the journal).
  A journaled node's accessor keeps the node's branch-scoped layer in front
  of its journaled rows, so a key a scope shadows is refused as a scope
  violation rather than served by the global row.
  Without execution stores a journaled node keeps read-only handles whose
  refused writes say "journaled effects need execution stores"
  (`Manager::handle_any_read_only_because` is new); stateful, control and
  agent `Journaled` actions stay read-only until their iterations are
  journaled. A unit that fails locally (non-retryable) after its call
  succeeded — or a session the provider committed although its body
  failed — records the effect applied without output, never a provider
  rejection; only a call classified `rejected` records one. A grant whose
  budget the attempt's registration (the strict admission lock and
  reading) spent is explained not crossed and the attempt refused unsent;
  an expired unit deadline wins before the operation is polled again. New counters: `nebula_effect_journal_prepares_total{phase}`,
  `nebula_effect_journal_refusals_total{step,refusal}`,
  `nebula_effect_journal_verdicts_total{code}`.

- **`OperationProtocolRecord` counts not-crossed calls.** The record gains
  `not_crossed` (with `not_crossed()`, `crossed_invocations()`, the builder
  setter `not_crossed`, and the constant `GRANT_CEILING`). It lives in the
  existing protocol JSON payload, so no migration is needed: it is omitted when
  zero, keeping such records byte-identical, and a record written before it
  existed decodes with one not-crossed call when its latest disposition was
  `BeforeBoundary`, zero otherwise. `validate()` now requires
  `not_crossed <= invocations <= GRANT_CEILING`, bounds only the
  possibly-crossed calls by `max_invocations`, and rejects a `BeforeBoundary`
  disposition without a not-crossed call or an outstanding/ambiguous call
  counted as not crossed.

- **Breaking (workspace-internal): `EffectSlotBinding` gains `provider_key`.**
  The public-field struct now carries `provider_key:
  Option<ProviderIdempotencyKey>`; every struct literal must set it (the
  remote-effect driver passes `None`). `OperationLedger` gains the required
  method `read_occurrences`, so external implementations must add it, and
  `OperationLedgerError` gains `InvalidOccurrence`. `OperationMismatch` now
  also covers a differing provider key.

- **A resource handle is bound to the caller that built it.**
  `Manager::handle` / `handle_for_identity` link the context's
  cancellation token: once it fires, a unit whose first attempt was not
  granted yet (queued for quota, the row gate, a strict read or its
  checkout, or not started) settles `Cancelled` / `NotSent`, and the grant
  re-checks it; after the first grant it is ignored.
  `Submission::with_deadline` still only shortens a unit's deadline. The
  derive's error for a `#[resource]` field of another type now lists
  `ResourceHandle<T>`.
- **A managed unit pins its credential slots at its first grant**, not when
  it starts: the first attempt runs on the binding its final admission (and,
  on a strict manager, its credential read) validated. The pin is bracketed
  by the slots' generations and retaken when a rotation races it; a refused
  first attempt keeps no pin. `Attempt::credentials()` is unchanged for every
  attempt of a unit. The SDK's `integration::resource` docs now lead with
  the managed call facade.

- **The worker's resource manager is strict per acquire.** `apps/worker`
  composes its resource manager with the credential resolver's availability
  observer, so every credential-bound resource it activates reads the bound
  credential's availability before each acquire and create. Credentialed
  egress is therefore no more available than the credential store: while the
  store is unreachable, new credentialed work is refused
  (`CredentialUnavailable { reason: CheckUnavailable }`, retry after 1 s)
  instead of running on unverified credentials; work already admitted
  continues. Each new credentialed unit costs one secret-free head read
  (coalesced across concurrent acquires of the same credential).

- **Breaking: the storage seam and the runtime crates that ride it.** This milestone is a
  `feat!` across six crates. `nebula-storage-port` replaces
  `OperationLedger::commit_outcome` with a command-driven `advance`, retypes
  `OperationLedgerAdjudicator::adjudicate` to take frozen outcome evidence,
  adds a required worker-flavor argument to `JobDispatchQueue::claim_pending`
  and a required `ControlQueue::claim_pending_for_flavor`, and turns
  `JobDispatchMsg::required_worker_flavor_id` from an `Option` into a required
  field. `nebula-engine` gains required plan/flavor pins on `ExecutionState`
  and a non-optional operation ledger in `ExecutionStores`; `nebula-execution`
  gains public checkpoint state; `nebula-plugin`, `nebula-api` and
  `nebula-orchestrator` shift with them. The workspace release train advances
  from `0.1.0` to `0.2.0`, including the constructor retype that automated
  semver analysis does not detect when arity stays unchanged.

- **tower-http 0.7 and the OpenTelemetry family 0.32 / 0.33.** These are
  semver-major bumps, so the previous `cargo update` pass could not take them
  and — importantly — `cargo outdated` does not report them either: every
  dependency here is declared through `[workspace.dependencies]` and inherited
  with `workspace = true`, which that tool does not resolve, so it answers "all
  dependencies are up to date" while majors are outstanding. Treat dependabot,
  not `cargo outdated`, as the authority for this workspace.
  The four OpenTelemetry crates (`opentelemetry` 0.32, `opentelemetry-otlp`
  0.32, `opentelemetry_sdk` 0.32.1, `tracing-opentelemetry` 0.33) move together
  on purpose: bumping only `tracing-opentelemetry`, as the standalone dependabot
  PR proposed, would link two incompatible `opentelemetry` versions at once.
  Moving the set also collapsed a `reqwest` duplicate — `opentelemetry-http`
  0.31 pinned its own reqwest 0.12 alongside the workspace's 0.13. No source
  changes were needed; the API → control-queue → engine → action trace chain,
  W3C propagation and OTLP metric export are verified by the existing
  `OTEL_E2E_TEST` suite on the new versions.
- **(breaking) Rust 1.97.1 is the pinned toolchain and the MSRV.** `rust-version`
  moves `1.96` → `1.97` across the workspace, together with
  `rust-toolchain.toml`, `clippy.toml` `msrv`, every CI/nightly workflow pin, and
  the documented requirement in `README.md` / `AGENTS.md` / `CONTRIBUTING.md`.
  Consumers building on 1.96 must upgrade. Note that 1.97 enables the v0 symbol
  mangling scheme by default, so profiler and debugger symbol output changes
  shape (`rustc -C symbol-mangling-version=legacy` restores the old form).
- **Dependencies refreshed to latest, and `syn` upgraded to 3.0.** The
  proc-macro toolchain (`syn` / `quote` / `proc-macro2`) moved into
  `[workspace.dependencies]`; the eight derive crates now take it with
  `workspace = true` instead of eight independent pins that had already drifted
  between `"2.0"` and `"2"`. syn 3 migration was two call sites: `TypePath`
  gained an `attrs` field (all `Type` variants now carry attributes), and
  `ItemImpl::trait_` dropped its `Option<Bang>` element — negative-impl
  detection moved to `ImplModifiers`, which this workspace does not inspect
  (any trait impl is rejected by `#[credential]` regardless of polarity).
  `cargo update` picked up the remaining compatible bumps.
- **Feature-hygiene and MSRV CI jobs now deny rustc warnings** via Cargo 1.97's
  `build.warnings` (`CARGO_BUILD_WARNINGS: deny`). The clippy job only sees the
  workspace-level all / default / no-default configurations; a warning that
  fires solely under one isolated feature previously passed unnoticed through
  `cargo hack check --each-feature`, which is exactly the blind spot that job
  exists to cover.
- **(breaking) `nebula-sdk` is curated by persona, not workspace topology.**
  Broad `nebula_sdk::nebula_{action,core,credential,plugin,resource,schema,
  validator,workflow}` re-exports are gone. The currently verified one-dependency
  path is the manual/builder subset through `prelude`, `integration`, builders,
  and testing/runtime façades, plus the Action, Credential, Plugin, Resource,
  Schema, and Validator procedural-derive families. Generated derive paths
  support a renamed SDK dependency and explicitly renamed leaf dependencies;
  direct implementation-crate use remains unsupported.
- **(breaking) Credential persistence contracts moved down.** Consumers of
  the old credential-local RPITIT/dyn store bridge migrate to the directly
  object-safe `nebula_storage_port::CredentialPersistence` and port DTOs.
  This is an unsupported technical workspace contract, not an integration SDK
  surface, and there are no compatibility aliases.
- **(breaking) Membership authorization reads are snapshot-based.**
  `MembershipStore` implementors must add `get_tenant_membership` and return the
  organization plus optional workspace roles from one logical snapshot. RBAC
  and bounded-context authorities no longer reconstruct one decision from two
  independent point reads.
- **(breaking) Typed workspace paths are verified against the canonical
  directory.** `WorkspaceResolver` implementors must add
  `resolve_by_id(org_id, workspace_id)`. Middleware and credential authority no
  longer treat well-formed organization/workspace path IDs as proof that the
  workspace exists; they resolve the pair before making a membership decision.
- **(breaking) Production credential adapters moved to the application.** Key
  policy, SQLite selection, registry/catalog projection, refresh HTTP transport,
  encryption/audit wiring, and the authenticated gateway now live in
  `apps/server`. The similarly shaped API factory, registry adapter, and HTTP
  transport are available only behind unsupported `test-util`; default
  `nebula-api` has no direct credential implementation dependency.
- **(breaking) Webhook secret resolution is an API-owned port.** The public
  `CredentialBackedWebhookSecretResolver` and `mint_whsec` implementation
  helpers were removed from `nebula-api`. Composition roots implement
  `WebhookSecretResolver` using the closed, secret-free
  `SecretResolutionError`; the first-party credential-backed adapter now lives
  in `apps/server`.
- **(breaking) Audit sink failure is explicitly non-atomic.** `AuditLayer`
  propagates a sink error but never issues a compensating delete after an inner
  mutation has committed. The old CreateOnly rollback could delete a newer
  concurrent CAS write. Callers must reconcile a reported audit failure because
  the mutation may already be durable; K3 owns transactional outbox/ledger
  closure.
- **Credential mutations have one validator.** Create, update, and acquisition
  commands no longer run a competing API schema precheck. After the one
  credential-authority decision, `CredentialService` performs the canonical
  validate→resolve pipeline and returns structural path/code issues through the
  gateway. `CredentialSchemaPort` is catalog/form-schema read-model only; its
  absence does not make mutation routes return 503.
- **Breaking Plane-A OAuth Rust migration.** `AuthBackend` implementors must
  add `cancel_oauth(provider, state, redirect_uri)`. `OAuthCompletion` is now a
  non-exhaustive enum (`SessionCreated` or `MfaRequired`) rather than a cloneable
  struct, and callback query construction must account for the provider-error
  lane; `OAuthCallbackParams` is now non-exhaustive so future standard callback
  fields can be added without repeating this break. Raw Axum handlers remain a
  technical boundary; supported integrations should consume the HTTP contract
  or `nebula-sdk`, not construct handler DTOs directly.
- **Breaking auth diagnostic hardening.** `Debug` for login/reset/verify/MFA
  DTOs, session records, freshly minted PATs, token-creation responses, and
  service-account key responses and email envelopes/messages now preserves
  type/shape diagnostics while
  redacting passwords, TOTP values, reset/verification/challenge tokens,
  session/CSRF authority, PAT plaintext/hash material, MFA seeds, recipients,
  and message bodies. Secret-bearing authority values are no longer `Clone`:
  the password wrapper, live session, password/MFA outcome, MFA enrollment,
  OAuth start, freshly minted PAT, and one-time token/key responses must be
  moved through their single-owner path.
- **(breaking, security) Configuration and generated-client secret safety.**
  `ApiConfig`, its OAuth credential containers, and `SmtpEmailConfig` are now
  move-only so JWT, API-key, OAuth, and SMTP authority cannot be multiplied by
  a broad configuration clone. Serializing `ApiConfig` also omits static
  `api_keys` entirely. OpenAPI marks freshly generated PATs and service-account
  keys as response-only (`readOnly`) rather than request-only (`writeOnly`), so
  generated clients retain the one-time credential in creation responses
  without offering it as request input.
- **(breaking) Plane-A OAuth transport internals are private runtime state.**
  The former public `transport::oauth::{discovery,flow,http,userinfo}` modules,
  endpoint/config override types, raw HTTP helpers, PKCE internals, and custom-
  cfg bypass surface are removed. Composition roots receive only the opaque
  `OAuthIdentityRuntime` plus its secret-free build error; HTTP integrations
  use the versioned API and supported Rust integrations use `nebula-sdk`.
- **(breaking) Identity persistence contracts carry no reusable plaintext
  authority.** `UserRow::mfa_secret` becomes `mfa_secret_envelope`; storage-port
  user reads return `Arc<UserRow>` and the identity row is move-only with
  redacted diagnostics. Storage `SessionRow::id` becomes `token_digest`, new
  writes use `SessionDraft` plus a separately presented token, and
  `SessionRepo::{create,get,touch,revoke}` accept the presented token at the
  repository boundary. `OAuthStateRepo::create` becomes atomic `admit` with
  closed `Created | AtCapacity | Contended` outcomes; secret-bearing
  `UserRow`, `SessionRow`, `SessionDraft`, and `OAuthStateRow` values are
  move-only.
- **(breaking) Encryption-key providers return atomic generations.**
  `KeyProvider::{current_key,version}` is replaced by one `current() ->
  KeySnapshot`, whose validated key id and `Arc<EncryptionKey>` come from the
  same observation. External providers must synchronize rotation and return a
  new key id whenever key bytes change.
- **(breaking, security) Session bearers are cookie-only.** Successful
  password, MFA, and OAuth login responses no longer serialize `session_id`.
  The bearer exists only in the `Secure; HttpOnly` session cookie, preserving
  its XSS-containment boundary; JSON retains the non-bearer CSRF token needed
  by clients for the double-submit contract.
- **(breaking) Fixed browser-session protocol and Rust auth contract.** The
  former `nebula_session` / `nebula_csrf` cookies become
  `__Host-nebula-session` / `__Host-nebula-csrf`; `CookieConfig` and
  `ApiConfig::cookies` are removed because the runtime now fixes
  `Secure; Path=/; SameSite=Lax`, no `Domain`, a 14-day TTL, and `HttpOnly`
  only on the session cookie. `AuthMethod::Session` becomes
  `Session { authenticated_at }`, and `AuthBackend::get_principal_by_session`
  returns the session-authentication metadata required by fresh-session
  policy. Migration `0038` intentionally invalidates existing sessions while
  replacing persisted raw bearers with lookup digests. Operators must perform
  a coordinated cutover (mixed old/new nodes are unsupported) and users must
  authenticate again; browser clients must discard both legacy cookie names.
- **Webhook signing secrets are one-owner diagnostics.** The one-time
  registration response now redacts its `signing_secret` in `Debug`, is
  non-`Clone`, and describes the generated value as response-only in OpenAPI.
  `HmacSecret`, `WebhookActivationSpec`, and `GenericWebhookAction` are likewise
  move-only; webhook activation handles and endpoint providers redact the
  nonce-bearing capability URL, and the concrete endpoint provider is
  non-`Clone`. Integrations must move these authority-bearing values into the
  trusted factory/runtime rather than retaining broad clones.
- **(breaking) Webhook factory failures are a closed, secret-free contract.**
  `FactoryError::InvalidSpec.reason` and `FactoryError::UnknownKind` now accept
  only `&'static str`, preventing implementations from forwarding operator
  JSON or secret material into logs and problem responses. The unused
  `SecretResolution` variant is removed: authority resolution belongs before
  factory admission, and integrations must map failures to a static provider-
  owned classification.
- **(breaking, security) Idempotency replay is explicit and secret-free.**
  `IdempotencyLayer` now defaults to no replay-safe routes and requires an
  explicit matched-route allow-list. First-party composition opts in only
  authenticated POST contracts without one-time authority; auth/session, PAT,
  service-account, webhook activation, and interactive credential responses
  bypass cache lookup and storage. `Set-Cookie` and `Cache-Control: no-store`
  provide a second response-side veto, and cached-record `Debug` output redacts
  headers, bodies, and fingerprints across API, storage, and storage-port.
- **Breaking metrics vocabulary.** The parked Microsoft Plane-A profile and
  public `auth_oauth_provider::MICROSOFT` label were removed; the closed metric
  provider vocabulary is exactly `google|github` until another authority-bound
  profile is reviewed and implemented.
- **Closed provider wire tokens.** `OAuthProvider` now pins both serde and
  OpenAPI spellings explicitly to `google|github`; generated clients no longer
  receive the mechanical but invalid `git_hub` spelling for GitHub.
- **Release train:** these changes follow the released `0.1.0` frontier and
  contain intentional semver-major findings for pre-1.0 crates. The Unreleased
  train must be versioned as at least `0.2.0` by the release workflow; it must
  not be published again as `0.1.x`.
- **(breaking, security) Plane-A backend injection is runtime-based.**
  `InMemoryAuthBackend::with_oauth_providers` and
  `PgAuthBackend::with_oauth_providers` are replaced by
  `with_oauth_runtime(Arc<OAuthIdentityRuntime>)`. `AuthError` no longer carries
  attacker/provider-controlled OAuth payloads:
  `ProviderNotConfigured { provider }` and `OAuthFailed(String)` are now
  payload-free unit variants with fixed public messages. `AuthError` and
  `OAuthProvider` are now `#[non_exhaustive]`; downstream exhaustive matches
  must add a wildcard arm.
- **(breaking) `Topology<R>` async hooks are RPITIT, not `#[async_trait]`** —
  the five async hooks (`create_entry`, `accept`, `prepare`, `on_release`,
  `dispatch_credential_hook`) now return `impl Future<Output = …> + Send`
  instead of going through `async_trait`'s `Box<dyn Future>` shim. Custom
  topology authors: drop `#[async_trait]` from your `impl Topology<R>` block;
  keep plain `async fn` bodies. The same applies to the provider-hook traits
  the built-in topologies drive — `PoolProvider::recycle` /
  `PoolProvider::prepare` and `BoundedProvider::reset` are also RPITIT; drop
  `#[async_trait]` from those overrides too if you had one.
  `ResidentProvider` has no async hooks (nothing to migrate there).
  `Provider` is unchanged and still uses `#[async_trait]`. Drops three heap
  allocations per cache-hit acquire+release round trip on the default hook path.
- **(breaking) Public error and open taxonomy enums are now `#[non_exhaustive]`**
  for additive semver evolution — 10 error enums (credential, core, schema,
  resource, plugin, metadata) and 22 open outcome/event/state enums (credential
  rotation, resource, action). Closed sets stay exhaustive on purpose:
  protocol-bounded OAuth `GrantType`/`PkceMethod`/`AuthStyle`, security-critical
  `SignaturePolicy`, codegen-driving `SlotKind`, and metric-label-pinned
  `SlotDispatchOutcome`/`RecycleOutcome`.
- **Library-first: docs are now compile-checked** — converted 176 `ignore`d
  doctests to runnable / `no_run` examples across 16 crates (fixing API drift
  the `ignore` had masked); the workspace now has **zero `ignore` Rust doctest
  fences** (proc-macro derive examples are honest `text` pointing at the parent
  crate's runnable example). Hardened the CI doc gate to
  `--document-private-items`.
- **Library-first: tighter public surface** — 31 accidental `pub` items lowered
  to `pub(crate)` with `#![warn(unreachable_pub)]` guards on six crates; README
  crate map synced (orchestrator/worker/plugin-core; SQLite adapter status).
- **`nebula-resource`:** crate documentation scrubbed of plan-IDs, ADR
  numbers, internal issue/PR references, and stale temp-file links.
  Rewrote `docs/README.md` and `docs/topology-reference.md` to the v4
  three-topology surface (`Pooled`, `Resident`, `Bounded` with sealed
  `Cap` typestate). Added `# Errors` / `# Cancellation` / `# Drop` /
  `# Panics` sections to the `Resource` trait lifecycle methods, the
  `ResourceGuard` type, and the `Manager::register` / `acquire_*`
  entry points.
- Renamed runnable examples from `m6_*` to `resource_*`
  (`m6_postgres_pool` → `resource_postgres_pool`,
  `m6_resident_http` → `resource_resident_http`,
  `m6_telegram_multi_workflow` → `resource_telegram_multi_workflow`).
  Workspace `cargo run -p nebula-examples --example …` invocations
  updated accordingly.

### Removed

- **(breaking) Migration fossils retired ahead of the first release.** The
  workspace kept several `#[deprecated]` shims whose only job was to keep a
  pre-carve-out import path alive; each one is now gone rather than shipping
  into 0.1.0:
  - `nebula-credential`: the deprecated `AuthStyle` re-exports on
    `credentials`, `credentials::oauth2`, and `credentials::oauth2_config`.
    `AuthStyle` is owned by the scheme contract layer — import
    `nebula_credential::AuthStyle` or `scheme::oauth2::AuthStyle`.
  - `nebula-log`: the `field::NODE_ID` alias (use `field::NODE_KEY`) and the
    dead private `emit_to_hooks` dispatcher (`emit_to_hooks_inline` /
    `emit_to_hooks_bounded` are the real entry points).
  - `nebula-validator`: the `compose!` and `any_of!` macros. Composition is
    `ValidateExt` method chaining — `v1.and(v2)` / `v1.or(v2)` — which is what
    the macros expanded to anyway. This closes the removal already planned in
    the crate's `docs/DESIGN.md`.
  - `nebula-api`: the `EmailEnvelope` snapshot shim.
    `InMemoryAuthBackend::emails()` now returns the port's own
    `Vec<EmailMessage>`, so tests read the token from `body` and compare
    `kind` against the typed `EmailKind` instead of a stringly label.
- **(breaking, security) Legacy credential authority/store surfaces.** Removed
  the credential-local `CredentialStore`/erased dyn bridge, tenancy's
  metadata-keyed credential scope layer/resolver, public optional-owner
  authority, and broad SDK crate re-exports. No compatibility alias or supported
  API/SDK raw handle replaces them; trusted technical code uses the new
  storage-port contract directly.
- **(breaking, security) Raw Plane-A OAuth internals are no longer public.**
  `transport::oauth` and its former `discovery`, `flow`, `http`, and `userinfo`
  modules are crate-private. This removes the raw singleton client, standalone
  URL validators, discovery/userinfo wire values and errors, and the
  test-only discovery bypass from downstream reach. OAuth state/PKCE helpers
  are also private. The in-memory backend encodes replay protection through
  atomic remove-on-consume, while Postgres retains its durable,
  provider-aware atomic consume contract.
- **(breaking) Raw credential persistence access is no longer exposed by the
  supported credential/API surface.**
  Integrations using `CredentialService::credential_store_handle()` must use
  scoped facade methods instead; `CredentialHead::last_validated_at` exposes
  lifecycle metadata needed by supported callers without granting raw-store
  or write-authority access. `CredentialPersistence` remains a public but
  unsupported technical port for trusted workspace composition.
- **(breaking, security) Raw Plane-B OAuth ceremony routes were removed.**
  Clients must start and continue credential acquisition through the universal
  workspace-scoped `/credentials/resolve` and `/credentials/resolve/continue`
  endpoints. Plane-A identity OAuth routes are unchanged. The default
  credential catalog no longer advertises the unfinished `oauth2` adapter.

- `nebula-resource::docs/recovery.md` `WatchdogHandle` /
  `WatchdogConfig` section — these types are not in the public surface.
  Drive `Resource::check()` directly or compose `nebula-resilience`'s
  health-probe layer.

## How to read this file

- **Added** — new public API or capability.
- **Changed** — non-breaking behavior changes, refactors, or documentation
  improvements that may change reader expectations.
- **Deprecated** — public API still present but slated for removal.
- **Removed** — public API gone in this release.
- **Fixed** — bug fixes.
- **Security** — security-relevant fixes.

Per-crate changelogs may appear under `crates/<name>/CHANGELOG.md` once a
crate stabilises. Until then, this workspace-level changelog is the single
source of truth.

[Unreleased]: https://github.com/vanyastaff/nebula/compare/v0.33.0...HEAD
[0.33.0]: https://github.com/vanyastaff/nebula/releases/tag/v0.33.0
