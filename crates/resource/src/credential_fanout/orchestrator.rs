//! Fan-out dispatch methods for [`ResourceFanoutIndex`].
//!
//! Splits the dispatch orchestration — `dispatch_refresh`, `dispatch_revoke`,
//! and the shared `dispatch` skeleton — out of `index.rs` so that the
//! reverse-index data structure and its lookup/bind/unbind operations stay
//! in one file and the Manager-calling orchestration lives here.
//!
//! [`FanoutOp`] and [`RowOutcome`] are private dispatch details used only
//! within this module.

use std::time::Duration;

use nebula_core::CredentialKey;
use nebula_credential::{Capabilities, CredentialId, CredentialSlotResolver, TenantScope};
use tokio_util::sync::CancellationToken;

use super::index::{ResourceFanoutIndex, RevokeAdmissionClaim, RotationOutcome};

impl ResourceFanoutIndex {
    /// Applies the synchronous phase of a revoke before the driver returns to
    /// polling either event bus. Slow drain and hook work is left in the
    /// pending-admission ledger for a background task.
    pub(crate) fn prepare_revoke(
        &self,
        cid: CredentialId,
        mgr: &crate::Manager,
        retain_terminal_credential_revoke: bool,
    ) -> RotationOutcome {
        let has_staged_binding = self.has_staged_binding(&cid);
        let mut summary = RotationOutcome::default();
        let Some((tainted, failed)) = mgr.fence_published_credential_bindings(
            self,
            cid,
            retain_terminal_credential_revoke,
            retain_terminal_credential_revoke,
        ) else {
            return summary;
        };
        summary.failed += failed;
        for (binding, tainted) in tainted {
            self.remember_pending_revoke(
                cid,
                binding.resource_key,
                &binding.slot_name,
                tainted.managed_handle(),
            );
        }
        summary.failed += usize::from(has_staged_binding);
        summary
    }

    fn prepare_durable_tombstone(
        &self,
        cid: CredentialId,
        mgr: &crate::Manager,
    ) -> RotationOutcome {
        let has_staged_binding = self.has_staged_binding(&cid);
        let mut summary = RotationOutcome::default();
        let Some((tainted, failed)) =
            mgr.fence_published_credential_bindings(self, cid, true, true)
        else {
            return summary;
        };
        summary.failed += failed;
        for (binding, tainted) in tainted {
            self.remember_pending_revoke(
                cid,
                binding.resource_key,
                &binding.slot_name,
                tainted.managed_handle(),
            );
        }
        summary.failed += usize::from(has_staged_binding);
        summary
    }

    pub(crate) async fn finish_prepared_revoke(
        &self,
        cid: CredentialId,
        mgr: &crate::Manager,
    ) -> RotationOutcome {
        self.retry_pending_revoke_admissions_for(mgr, Some(cid))
            .await
    }

    /// Projects the owner-qualified durable replacement, installs the new
    /// guard, and only then dispatches the resource refresh hook for every
    /// affected row.
    pub async fn dispatch_material_replacement(
        &self,
        cid: CredentialId,
        scope: &TenantScope,
        credential_key: &CredentialKey,
        resolver: &dyn CredentialSlotResolver,
        mgr: &crate::Manager,
    ) -> RotationOutcome {
        self.replace_material(
            cid,
            (scope, credential_key, None),
            resolver,
            mgr,
            HookWatch::UntilItEnds,
        )
        .await
    }

    /// [`dispatch_material_replacement`](Self::dispatch_material_replacement)
    /// with a choice of how long each row's hook is watched. Under the
    /// `sequence` of a retained context, a row serves again as soon as its own
    /// part is done.
    pub(crate) async fn replace_material(
        &self,
        cid: CredentialId,
        (scope, credential_key, sequence): (&TenantScope, &CredentialKey, Option<u64>),
        resolver: &dyn CredentialSlotResolver,
        mgr: &crate::Manager,
        watch: HookWatch,
    ) -> RotationOutcome {
        let affected = self.affected(&cid);
        let has_published_binding = !affected.is_empty();
        let has_staged_binding = self.has_staged_binding(&cid);
        let dispatches = affected.into_iter().map(|binding| async move {
            let Ok(projection_permit) = self.projection_admission.acquire().await else {
                return RowOutcome::Failed {
                    drain_timed_out: false,
                };
            };
            // Pin the registration before credential I/O. A replacement row
            // with identical routing keys must never receive this result.
            let managed = match mgr.lookup_published_credential_binding(self, &cid, &binding) {
                Ok(managed) => managed,
                Err(_) => {
                    return RowOutcome::Failed {
                        drain_timed_out: false,
                    };
                },
            };
            if managed.is_tainted() {
                let pending = self.pending_revokes().into_iter().find(|entry| {
                    entry.credential_id == cid
                        && entry.slot == binding.slot_name
                        && std::sync::Arc::ptr_eq(&entry.managed, &managed)
                });
                let Some(claim) = pending
                    .as_ref()
                    .and_then(|entry| self.claim_pending_revoke(entry))
                else {
                    return RowOutcome::Success {
                        drain_timed_out: false,
                    };
                };
                drop(projection_permit);
                let retry_key = claim.entry.key.clone();
                let retry_slot = claim.entry.slot.clone();
                let retry_managed = std::sync::Arc::clone(&claim.entry.managed);
                let mut claim = Some(claim);
                let (tail, admission) = mgr
                    .retry_tainted_revoke_admission(
                        &retry_key,
                        &retry_slot,
                        retry_managed,
                        Duration::from_secs(30),
                        || {
                            if let Some(claim) = claim.take() {
                                claim.accepted();
                            }
                        },
                    )
                    .await;
                settle_revoke_claim(claim, admission);
                return revoke_tail_outcome(tail);
            }
            let Some((generation, metadata)) =
                managed.credential_slot_projection(&binding.slot_name)
            else {
                return RowOutcome::Failed {
                    drain_timed_out: false,
                };
            };
            let projection_is_current = metadata.as_ref().is_some_and(|metadata| {
                metadata.credential_id() == cid
                    && metadata.credential_key() == credential_key
                    && metadata.scope().map(TenantScope::owner_id) == Some(scope.owner_id())
            });
            if !(projection_is_current || generation == 0 && metadata.is_none()) {
                return RowOutcome::Failed {
                    drain_timed_out: false,
                };
            }
            let receiver = std::sync::Arc::clone(&managed);
            let outcome = project_and_refresh(
                self,
                mgr,
                managed,
                ProjectionTarget {
                    binding: &binding,
                    slot: &binding.slot_name,
                    generation,
                    scope,
                    credential_id: cid,
                    credential_key: credential_key.clone(),
                    install_live: true,
                    watch,
                },
                resolver,
                projection_permit,
            )
            .await;
            if let Some(sequence) = sequence
                && outcome.is_settled()
            {
                mgr.settle_credential_binding(self, &cid, sequence, &binding, &receiver);
            }
            outcome
        });
        let outcomes = futures::future::join_all(dispatches).await;
        let mut summary = summarize_row_outcomes(outcomes);
        // A registration that has staged its reverse-index ownership is not
        // routable until the manager publishes it. Keep the authoritative
        // material context for reconciliation even when every already-live
        // row succeeded during this dispatch.
        summary.failed += usize::from(has_staged_binding || !has_published_binding);
        summary
    }

    /// Reconcile live projections against credential-owned durable state.
    /// Events only accelerate this scan; loss, lag and driver restart cannot
    /// permanently strand a guard at an older material epoch.
    ///
    /// With a resolver that exposes a [`CredentialAvailabilityObserver`]
    /// (`nebula_credential`), a row whose installed projection is current is
    /// checked head-first, without decrypting: a blocked credential suspends
    /// the row, a refresh in flight changes nothing, an available credential
    /// at the installed material reopens a suspended row, a newer material is
    /// projected and installed (which also reopens), and an absent head falls
    /// back to projection (the tombstone path). An unavailable store or a
    /// timed-out observation changes no gate. Without an observer every row
    /// is re-projected, and a same-material block reported by the projection
    /// suspends the row.
    ///
    /// `hint` says why a targeted scan runs: only a
    /// [`ScanHint::Refreshed`] scan dispatches the legacy refresh hook to
    /// context-less bindings.
    ///
    /// [`CredentialAvailabilityObserver`]: nebula_credential::CredentialAvailabilityObserver
    pub(crate) async fn reconcile_material(
        &self,
        mgr: &crate::Manager,
        resolver: &dyn CredentialSlotResolver,
        credential_id: Option<CredentialId>,
        hint: ScanHint,
    ) -> RotationOutcome {
        use futures::FutureExt;

        let mut summary = RotationOutcome::default();
        let mut projections = Vec::new();
        let targeted_refresh = credential_id.is_some() && hint == ScanHint::Refreshed;
        let observer = resolver.as_availability_observer();
        for (bound_credential_id, binding, context) in self.published_bindings(credential_id) {
            let Some((credential_scope, credential_key)) = context else {
                if targeted_refresh {
                    projections.push(
                        refresh_binding(
                            self,
                            bound_credential_id,
                            mgr,
                            binding,
                            Duration::from_secs(30),
                        )
                        .boxed(),
                    );
                }
                continue;
            };
            let Ok(managed) =
                mgr.lookup_published_credential_binding(self, &bound_credential_id, &binding)
            else {
                projections.push(
                    async {
                        RowOutcome::Failed {
                            drain_timed_out: false,
                        }
                    }
                    .boxed(),
                );
                continue;
            };
            if managed.is_tainted() {
                continue;
            }
            let Some((generation, metadata)) =
                managed.credential_slot_projection(&binding.slot_name)
            else {
                projections.push(
                    async {
                        RowOutcome::Failed {
                            drain_timed_out: false,
                        }
                    }
                    .boxed(),
                );
                continue;
            };
            let installed_epoch = metadata
                .as_ref()
                .filter(|metadata| {
                    metadata.credential_id() == bound_credential_id
                        && metadata.credential_key() == &credential_key
                        && metadata.scope() == Some(&credential_scope)
                })
                .map(nebula_credential::CredentialGuardMetadata::material_epoch);
            if let (Some(observer), Some(installed_epoch)) = (observer, installed_epoch) {
                projections.push(
                    async move {
                        let Ok(projection_permit) = self.projection_admission.acquire().await
                        else {
                            return RowOutcome::Failed {
                                drain_timed_out: false,
                            };
                        };
                        observe_then_reconcile(
                            self,
                            mgr,
                            managed,
                            ProjectionTarget {
                                binding: &binding,
                                slot: &binding.slot_name,
                                generation,
                                scope: &credential_scope,
                                credential_id: bound_credential_id,
                                credential_key,
                                install_live: true,
                                watch: HookWatch::Brief,
                            },
                            installed_epoch,
                            (resolver, observer),
                            projection_permit,
                        )
                        .await
                    }
                    .boxed(),
                );
                continue;
            }
            let install_live = match metadata {
                Some(_) if installed_epoch.is_some() => true,
                Some(_) => {
                    projections.push(
                        async {
                            RowOutcome::Failed {
                                drain_timed_out: false,
                            }
                        }
                        .boxed(),
                    );
                    continue;
                },
                None => generation == 0,
            };
            projections.push(
                async move {
                    let Ok(projection_permit) = self.projection_admission.acquire().await else {
                        return RowOutcome::Failed {
                            drain_timed_out: false,
                        };
                    };
                    project_and_refresh(
                        self,
                        mgr,
                        managed,
                        ProjectionTarget {
                            binding: &binding,
                            slot: &binding.slot_name,
                            generation,
                            scope: &credential_scope,
                            credential_id: bound_credential_id,
                            credential_key,
                            install_live,
                            watch: HookWatch::Brief,
                        },
                        resolver,
                        projection_permit,
                    )
                    .await
                }
                .boxed(),
            );
        }
        let outcomes = futures::future::join_all(projections).await;
        summary.add(summarize_row_outcomes(outcomes));
        if credential_id.is_none() {
            let retries = self.pending_material_contexts().into_iter().map(
                |(cid, scope, credential_key, context_sequence)| async move {
                    let outcome = self
                        .replace_material(
                            cid,
                            (&scope, &credential_key, Some(context_sequence)),
                            resolver,
                            mgr,
                            HookWatch::Brief,
                        )
                        .await;
                    if outcome.is_settled() {
                        self.complete_material_context(&cid, context_sequence, mgr);
                    }
                    outcome
                },
            );
            for outcome in futures::future::join_all(retries).await {
                summary.add(outcome);
            }
        }
        summary
    }

    pub(crate) async fn retry_pending_revoke_admissions(
        &self,
        mgr: &crate::Manager,
    ) -> RotationOutcome {
        self.retry_pending_revoke_admissions_for(mgr, None).await
    }

    async fn retry_pending_revoke_admissions_for(
        &self,
        mgr: &crate::Manager,
        credential_id: Option<CredentialId>,
    ) -> RotationOutcome {
        // Claim the whole eligible batch before awaiting any drain. Claims
        // exclude event delivery and other reconciliation passes, while
        // join_all gives every independently bounded row immediate progress.
        let claims = self
            .pending_revokes()
            .into_iter()
            .filter(|pending| {
                credential_id.is_none_or(|credential_id| pending.credential_id == credential_id)
            })
            .filter_map(|pending| self.claim_pending_revoke(&pending))
            .collect::<Vec<_>>();
        let tails = futures::future::join_all(claims.into_iter().map(|claim| async move {
            let retry_key = claim.entry.key.clone();
            let retry_slot = claim.entry.slot.clone();
            let retry_managed = std::sync::Arc::clone(&claim.entry.managed);
            let mut claim = Some(claim);
            let (tail, admission) = mgr
                .retry_tainted_revoke_admission(
                    &retry_key,
                    &retry_slot,
                    retry_managed,
                    Duration::from_secs(30),
                    || {
                        if let Some(claim) = claim.take() {
                            claim.accepted();
                        }
                    },
                )
                .await;
            settle_revoke_claim(claim, admission);
            revoke_tail_outcome(tail)
        }))
        .await;
        let mut summary = RotationOutcome::default();
        for tail in tails {
            summary.add(summarize_row_outcomes([tail]));
        }
        summary
    }

    /// Fans a completed credential refresh out to every resource registry
    /// row that resolved `cid`, calling
    /// an ownership-qualified [`Manager`](crate::Manager) refresh port per
    /// row.
    ///
    /// The engine (exec layer) owns rotation orchestration: it has already
    /// resolved and stored the fresh credential material before this is
    /// called; this method only translates the single rotation signal into
    /// the typed per-row resource port, and the resource layer never reaches
    /// back.
    ///
    /// **Per-resource timeout isolation.** All rows are driven concurrently
    /// via [`futures::future::join_all`]. Each manager port applies separate
    /// post-admission observation and queue-owned hook-execution budgets, so
    /// one slow, failed, timed-out, deferred, or abandoned row never aborts a
    /// sibling. Every row contributes exactly one dispatch count:
    /// `success + failed + timed_out + deferred + abandoned == affected_rows`.
    ///
    /// Identity routing: a multi-tenant `(key, scope)` has more than one
    /// resolved row, so `Manager::refresh_slot` (identity-agnostic) would
    /// fail closed with `Ambiguous`. This drives the slot-identity-pinned
    /// an exact published binding with the `slot_identity` recorded at
    /// [`bind`](ResourceFanoutIndex::bind) time so the rotation reaches exactly
    /// the resolved row and cannot cross into a replacement owner.
    ///
    /// Redaction: only the aggregate counts and per-row key / slot / scope /
    /// `slot_identity` / duration reach spans — never credential or secret
    /// material. The returned aggregate is a metrics/dashboard signal, **not**
    /// an audit record; the caller still owns any audit write.
    ///
    /// An empty `affected(cid)` returns
    /// [`RotationOutcome::default()`](RotationOutcome) (a no-op fan-out).
    ///
    /// # Cancel safety
    ///
    /// Dropping this future stops fan-out admission for rows that were not
    /// yet submitted. Hooks already admitted remain queue-owned and reach
    /// exactly one terminal metric/event; cancellation only loses this
    /// call's aggregate [`RotationOutcome`], not admitted execution.
    #[tracing::instrument(
        level = "debug",
        name = "nebula.credential.rotation.fanout_refresh",
        skip(self, mgr),
        fields(credential_id = %cid, affected, success, failed, timed_out, deferred, abandoned, drain_timed_out, observation_timed_out)
    )]
    pub async fn dispatch_refresh(
        &self,
        cid: CredentialId,
        mgr: &crate::Manager,
        per_resource_timeout: Duration,
    ) -> RotationOutcome {
        self.dispatch(cid, mgr, per_resource_timeout, FanoutOp::Refresh)
            .await
    }

    /// Fans a credential revoke (e.g. a lease revoke) out to every resource
    /// registry row that resolved `cid`, calling
    /// an ownership-qualified [`Manager`](crate::Manager) revoke port per row.
    ///
    /// Same per-resource timeout isolation, identity routing, redaction, and
    /// "aggregate is not an audit record" contract as
    /// [`dispatch_refresh`](Self::dispatch_refresh) — only the per-row port
    /// differs (exact-binding taint → drain → revoke hook).
    ///
    /// # Cancel safety
    ///
    /// A revoke row that already synchronously tainted its resource remains
    /// tainted. Hooks admitted before cancellation remain queue-owned and
    /// reach exactly one terminal metric/event; hooks not yet admitted do not
    /// run. Cancellation only prevents construction of the aggregate
    /// [`RotationOutcome`].
    #[tracing::instrument(
        level = "debug",
        name = "nebula.credential.rotation.fanout_revoke",
        skip(self, mgr),
        fields(credential_id = %cid, affected, success, failed, timed_out, deferred, abandoned, drain_timed_out, observation_timed_out)
    )]
    pub async fn dispatch_revoke(
        &self,
        cid: CredentialId,
        mgr: &crate::Manager,
        per_resource_timeout: Duration,
    ) -> RotationOutcome {
        let has_staged_binding = self.has_staged_binding(&cid);
        let mut outcome = self
            .dispatch(cid, mgr, per_resource_timeout, FanoutOp::Revoke)
            .await;
        outcome.failed += usize::from(has_staged_binding);
        outcome
    }

    /// Shared fan-out skeleton for [`dispatch_refresh`](Self::dispatch_refresh)
    /// and [`dispatch_revoke`](Self::dispatch_revoke).
    ///
    /// Snapshots `affected(cid)`, then drives every slot-identity-pinned
    /// `Manager` port concurrently via [`futures::future::join_all`]. Each
    /// port owns its per-resource budget: observation expiry returns typed
    /// deferral only for admitted work that has not started, without dropping
    /// queue ownership. Once started, a hook reaches its independently bounded
    /// terminal result. A slow, failed, deferred, or timed-out row therefore
    /// cannot abort a sibling.
    ///
    /// **Revoke is two-phase and cancellation-safe.**
    /// `Manager::revoke_slot_for_identity` is *not* called inside the
    /// deadline: a Rust `async fn` body is lazy, so a future dropped
    /// before its first poll would skip the synchronous taint and leave new
    /// acquires accepted on a credential whose revoke "timed out". Instead
    /// the synchronous `Manager::taint_slot_for_identity` runs **first,
    /// outside and before** the awaited drain/hook tail. A cancelled drain
    /// therefore leaves the row tainted. After hook admission, the queue owns
    /// execution and terminal observability even if this fan-out is dropped.
    /// A failed taint (resolution miss / shutting down) is the row's terminal
    /// outcome (`failed`); the drain tail is then not entered.
    ///
    /// Each row's `Bind` is moved into its own dispatch future (the snapshot
    /// from [`affected`](ResourceFanoutIndex::affected) is already an owned `Vec`, so no
    /// clone is added over the snapshot), keeping every future self-contained
    /// without `unsafe` lifetime juggling. Only key / slot / scope /
    /// `slot_identity` / duration / counts are logged — never credential
    /// material.
    async fn dispatch(
        &self,
        cid: CredentialId,
        mgr: &crate::Manager,
        per_resource_timeout: Duration,
        op: FanoutOp,
    ) -> RotationOutcome {
        let rows = self.affected(&cid);
        let affected = rows.len();
        tracing::Span::current().record("affected", affected);
        if rows.is_empty() {
            return RotationOutcome::default();
        }

        let op_name = op.as_str();
        let dispatches = rows.into_iter().map(|b| async move {
            match op {
                FanoutOp::Refresh => {
                    refresh_binding(self, cid, mgr, b, per_resource_timeout).await
                },
                FanoutOp::Revoke => {
                    // Phase 1 — SYNCHRONOUS taint, OUTSIDE the timeout. It is
                    // fully applied before `taint_slot_for` returns, so a
                    // subsequently-dropped timeout on the drain tail can
                    // never skip it. A taint failure
                    // (resolution miss / manager shutting down) is this
                    // row's terminal outcome — the drain tail is not entered.
                    let tainted = match mgr.taint_published_credential_binding(self, &cid, &b) {
                        Ok(t) => t,
                        Err(err) => {
                            tracing::warn!(
                                credential_id = %cid,
                                resource_key = %b.resource_key,
                                slot = %b.slot_name,
                                slot_identity = ?b.slot_identity,
                                error = %err,
                                "rotation fan-out: per-resource revoke taint failed; \
                                 siblings unaffected",
                            );
                            return RowOutcome::Failed {
                                drain_timed_out: false,
                            };
                        },
                    };
                    let managed = tainted.managed_handle();
                    let Some(claim) =
                        self.claim_revoke_admission(cid, &b.slot_name, &managed)
                    else {
                        return RowOutcome::Success {
                            drain_timed_out: false,
                        };
                    };
                    // Phase 2 — the cancellation-safe drain + revoke hook.
                    // `drain_and_revoke` is the SINGLE owner of the
                    // per-resource budget: it bounds the drain (best-effort
                    // — a timed-out drain still runs the hook) and the hook
                    // itself (a wedged hook is the only thing the budget
                    // cuts). It is therefore called WITHOUT an outer
                    // `tokio::time::timeout` wrapper — that wrapper used to
                    // be able to elapse on a slow drain and drop the whole
                    // future *before the hook ran*, silently skipping the
                    // documented "hook still runs after a timed-out drain"
                    // guarantee. The row is already tainted (phase 1); every
                    // tail outcome leaves it tainted.
                    let mut claim = Some(claim);
                    let (tail, admission) = mgr
                        .drain_and_revoke_with_admission(tainted, per_resource_timeout, || {
                            if let Some(claim) = claim.take() {
                                claim.accepted();
                            }
                        })
                        .await;
                    settle_revoke_claim(claim, admission);
                    match tail {
                        crate::RevokeTail::Done { drain } => RowOutcome::Success {
                            drain_timed_out: matches!(
                                drain,
                                crate::SlotDrainOutcome::TimedOut { .. }
                            ),
                        },
                        crate::RevokeTail::HookFailed { error, drain } => {
                            tracing::warn!(
                                credential_id = %cid,
                                resource_key = %b.resource_key,
                                slot = %b.slot_name,
                                slot_identity = ?b.slot_identity,
                                error = %error,
                                "rotation fan-out: per-resource revoke hook failed \
                                 (row stays tainted); siblings unaffected",
                            );
                            RowOutcome::Failed {
                                drain_timed_out: matches!(
                                    drain,
                                    crate::SlotDrainOutcome::TimedOut { .. }
                                ),
                            }
                        },
                        crate::RevokeTail::HookTimedOut { drain } => {
                            tracing::warn!(
                                credential_id = %cid,
                                resource_key = %b.resource_key,
                                slot = %b.slot_name,
                                slot_identity = ?b.slot_identity,
                                timeout_ms = per_resource_timeout.as_millis() as u64,
                                "rotation fan-out: per-resource revoke hook timed out \
                                 (drain already completed or also timed out; row stays \
                                 tainted, no new leases); siblings unaffected",
                            );
                            RowOutcome::TimedOut {
                                drain_timed_out: matches!(
                                    drain,
                                    crate::SlotDrainOutcome::TimedOut { .. }
                                ),
                            }
                        },
                        crate::RevokeTail::Deferred { drain, reason } => {
                            if let crate::SlotDrainOutcome::TimedOut {
                                outstanding_leases,
                            } = drain
                            {
                                tracing::warn!(
                                    credential_id = %cid,
                                    resource_key = %b.resource_key,
                                    slot = %b.slot_name,
                                    slot_identity = ?b.slot_identity,
                                    outstanding_leases,
                                    "rotation fan-out: revoke hook deferred after the per-resource drain timed out"
                                );
                            }
                            RowOutcome::Deferred {
                                drain_timed_out: matches!(
                                    drain,
                                    crate::SlotDrainOutcome::TimedOut { .. }
                                ),
                                observation_timed_out: matches!(
                                    reason,
                                    crate::SlotDeferralReason::ObservationTimedOut
                                ),
                            }
                        },
                        crate::RevokeTail::Abandoned { drain } => RowOutcome::Abandoned {
                            drain_timed_out: matches!(
                                drain,
                                crate::SlotDrainOutcome::TimedOut { .. }
                            ),
                        },
                    }
                },
            }
        });

        let results = futures::future::join_all(dispatches).await;

        let outcome = summarize_row_outcomes(results);

        tracing::Span::current().record("success", outcome.success);
        tracing::Span::current().record("failed", outcome.failed);
        tracing::Span::current().record("timed_out", outcome.timed_out);
        tracing::Span::current().record("deferred", outcome.deferred);
        tracing::Span::current().record("abandoned", outcome.abandoned);
        tracing::Span::current().record("drain_timed_out", outcome.drain_timed_out);
        tracing::Span::current().record("observation_timed_out", outcome.observation_timed_out);
        tracing::debug!(
            credential_id = %cid,
            affected,
            success = outcome.success,
            failed = outcome.failed,
            timed_out = outcome.timed_out,
            deferred = outcome.deferred,
            abandoned = outcome.abandoned,
            drain_timed_out = outcome.drain_timed_out,
            observation_timed_out = outcome.observation_timed_out,
            "rotation fan-out {op_name} complete",
        );
        outcome
    }
}

// Bound projection independently of queue-owned hook execution. Cancelling
// this future also cancels cooperative resolver work through the drop guard.
struct ProjectionTarget<'a> {
    binding: &'a crate::Bind,
    slot: &'a str,
    generation: u64,
    scope: &'a TenantScope,
    credential_id: CredentialId,
    credential_key: CredentialKey,
    install_live: bool,
    watch: HookWatch,
}

/// How long the driver watches a refresh hook it admitted. One scan or
/// dispatch runs at a time, so a hook watched to its end would hold up the
/// rows of every other credential for as long as its author's backend takes.
const BRIEF_HOOK_WATCH: Duration = Duration::from_secs(1);

/// How long a dispatch watches the refresh hooks it admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookWatch {
    /// Until each hook ends.
    UntilItEnds,
    /// For [`BRIEF_HOOK_WATCH`]. A slower hook is reported as deferred and
    /// wakes the driver when it ends, which then settles the row.
    Brief,
}

pub(super) struct DeferredHookWake {
    state: std::sync::atomic::AtomicU8,
    notify: std::sync::Arc<tokio::sync::Notify>,
}

impl DeferredHookWake {
    const COMPLETED: u8 = 1;
    const DEFERRED: u8 = 2;

    pub(super) fn new(notify: std::sync::Arc<tokio::sync::Notify>) -> Self {
        Self {
            state: std::sync::atomic::AtomicU8::new(0),
            notify,
        }
    }

    pub(super) fn completed(&self) {
        let previous = self
            .state
            .fetch_or(Self::COMPLETED, std::sync::atomic::Ordering::AcqRel);
        if previous & Self::DEFERRED != 0 {
            self.notify.notify_one();
        }
    }

    pub(super) fn arm_deferred(&self) {
        let previous = self
            .state
            .fetch_or(Self::DEFERRED, std::sync::atomic::Ordering::AcqRel);
        if previous & Self::COMPLETED != 0 {
            self.notify.notify_one();
        }
    }
}

/// Whether an install failed because the slot changed after its projection was
/// observed.
fn is_projection_changed(error: &crate::Error) -> bool {
    std::error::Error::source(error)
        .and_then(|source| source.downcast_ref::<crate::SlotInstallError>())
        .is_some_and(|source| matches!(source, crate::SlotInstallError::ProjectionChanged))
}

/// Whether `slot` holds material `epoch` of credential `cid`, or a newer one.
fn holds_material(
    managed: &dyn crate::registry::ManagedHandle,
    slot: &str,
    cid: CredentialId,
    epoch: u64,
) -> bool {
    managed
        .credential_slot_projection(slot)
        .and_then(|(_generation, installed)| installed)
        .is_some_and(|installed| {
            installed.credential_id() == cid && installed.material_epoch() >= epoch
        })
}

/// Whether the release queue still owns a refresh hook of `slot`.
fn hook_is_running(managed: &dyn crate::registry::ManagedHandle, slot: &str) -> bool {
    managed
        .pending_projection_hooks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(slot)
        .is_some_and(|hook| matches!(hook, crate::registry::ProjectionHookState::Admitted { .. }))
}

async fn project_and_refresh(
    index: &ResourceFanoutIndex,
    mgr: &crate::Manager,
    managed: std::sync::Arc<dyn crate::registry::ManagedHandle>,
    target: ProjectionTarget<'_>,
    resolver: &dyn CredentialSlotResolver,
    projection_permit: tokio::sync::SemaphorePermit<'_>,
) -> RowOutcome {
    let ProjectionTarget {
        binding,
        slot,
        generation,
        scope,
        credential_id: cid,
        credential_key,
        install_live,
        watch,
    } = target;
    // Captured before the credential is read: a successful resolve proves it
    // usable and may reopen a suspension, unless one landed after this point.
    let reopen = crate::manager::CredentialGateTicket::new(managed.credential_gate_epoch());
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let guard = match tokio::time::timeout(
        Duration::from_secs(30),
        resolver.resolve_slot(scope, cid, credential_key, Capabilities::empty(), cancel),
    )
    .await
    {
        Ok(Ok(guard)) => guard,
        Ok(Err(nebula_credential::CredentialSlotResolveError::Revoked)) => {
            // This resolver result is an authoritative durable tombstone,
            // unlike an independently revoked lease observation. Fence any
            // concurrent or future publication before handling this row.
            let key = managed.resource_key();
            tracing::warn!(
                credential_id = %cid,
                resource_key = %key,
                slot,
                "durable credential tombstone discovered during material reconciliation; revoking resource slot"
            );
            let pending_managed = std::sync::Arc::clone(&managed);
            let preparation = index.prepare_durable_tombstone(cid, mgr);
            if preparation.failed != 0 {
                return RowOutcome::Failed {
                    drain_timed_out: false,
                };
            }
            let Some(claim) = index.claim_revoke_admission(cid, slot, &pending_managed) else {
                drop(projection_permit);
                return RowOutcome::Success {
                    drain_timed_out: false,
                };
            };
            drop(projection_permit);
            let mut claim = Some(claim);
            let retry_key = key;
            let retry_managed = pending_managed;
            let (tail, admission) = mgr
                .retry_tainted_revoke_admission(
                    &retry_key,
                    slot,
                    retry_managed,
                    Duration::from_secs(30),
                    || {
                        if let Some(claim) = claim.take() {
                            claim.accepted();
                        }
                    },
                )
                .await;
            settle_revoke_claim(claim, admission);
            return revoke_tail_outcome(tail);
        },
        Ok(Err(error)) => {
            // A same-material block suspends the row: the credential denies
            // use at the material the row already holds. A refresh still in
            // flight is not a block and changes nothing.
            let reason = match error {
                nebula_credential::CredentialSlotResolveError::ReauthRequired => {
                    Some(crate::CredentialUnavailableReason::ReauthRequired)
                },
                nebula_credential::CredentialSlotResolveError::OperationBlocked { .. } => {
                    Some(crate::CredentialUnavailableReason::OperationBlocked)
                },
                _ => None,
            };
            if let Some(reason) = reason {
                suspend_row(index, mgr, cid, binding, &managed, reason, None);
            }
            tracing::warn!(credential_id = %cid, error = %error,
                "material replacement projection failed");
            return RowOutcome::Failed {
                drain_timed_out: false,
            };
        },
        Err(_) => {
            tracing::warn!(credential_id = %cid, "material replacement projection timed out");
            return RowOutcome::TimedOut {
                drain_timed_out: false,
            };
        },
    };
    if !install_live {
        drop(projection_permit);
        return RowOutcome::Success {
            drain_timed_out: false,
        };
    }
    let key = managed.resource_key();
    let material_epoch = guard.metadata().material_epoch();
    let row = std::sync::Arc::clone(&managed);
    let publication_binding = binding.clone();
    let hook_end_wake =
        std::sync::Arc::new(DeferredHookWake::new(index.material_hook_completion_wake()));
    let terminal_wake = std::sync::Arc::clone(&hook_end_wake);
    let installed = mgr.install_resolved(
        &key,
        slot,
        managed,
        guard,
        crate::manager::ResolvedAt {
            slot_generation: Some(generation),
            gate_ticket: Some(reopen),
        },
        (
            || {
                if !index.contains_published_binding(&cid, &publication_binding)
                    || index.terminal_publication_rejected(&cid)
                {
                    return Err(crate::Error::not_found(&publication_binding.resource_key));
                }
                Ok(())
            },
            move || {
                drop(projection_permit);
            },
            move || terminal_wake.completed(),
        ),
    );
    let hook = match installed {
        Ok(crate::manager::CredentialInstall::Admitted(hook)) => hook,
        Ok(crate::manager::CredentialInstall::Unchanged(
            crate::manager::EpochRefreshOutcome::Pending { .. },
        )) => {
            return RowOutcome::Deferred {
                drain_timed_out: false,
                observation_timed_out: false,
            };
        },
        // The row already holds this material or a newer one.
        Ok(crate::manager::CredentialInstall::Unchanged(_)) => {
            return RowOutcome::Success {
                drain_timed_out: false,
            };
        },
        // The activation of a stored row installs too, and may have done so
        // while this projection was being resolved.
        Err(error)
            if is_projection_changed(&error)
                && holds_material(&*row, slot, cid, material_epoch) =>
        {
            return if hook_is_running(&*row, slot) {
                RowOutcome::Deferred {
                    drain_timed_out: false,
                    observation_timed_out: false,
                }
            } else {
                RowOutcome::Success {
                    drain_timed_out: false,
                }
            };
        },
        Ok(crate::manager::CredentialInstall::HookRefused(error)) | Err(error) => {
            tracing::warn!(credential_id = %cid, resource_key = %key, slot, error = %error,
                "material replacement installation failed");
            return RowOutcome::Failed {
                drain_timed_out: false,
            };
        },
    };
    let observed = match watch {
        HookWatch::UntilItEnds => Some(mgr.observe_admitted(hook).await),
        HookWatch::Brief => mgr.observe_admitted_for(hook, BRIEF_HOOK_WATCH).await,
    };
    match observed {
        Some(Ok(crate::SlotDispatchOutcome::Completed { .. })) => RowOutcome::Success {
            drain_timed_out: false,
        },
        Some(Ok(crate::SlotDispatchOutcome::TimedOut { .. })) => {
            RowOutcome::InstalledWithoutHook(HookFailure::TimedOut)
        },
        Some(Ok(crate::SlotDispatchOutcome::Abandoned { .. })) => {
            RowOutcome::InstalledWithoutHook(HookFailure::Abandoned)
        },
        Some(Ok(crate::SlotDispatchOutcome::Deferred { reason, .. })) => {
            hook_end_wake.arm_deferred();
            RowOutcome::Deferred {
                drain_timed_out: false,
                observation_timed_out: matches!(
                    reason,
                    crate::SlotDeferralReason::ObservationTimedOut
                ),
            }
        },
        Some(Err(error)) => {
            tracing::warn!(credential_id = %cid, resource_key = %key, slot, error = %error,
                "credential refresh hook failed; the row holds the new material and its instances are brought up to date at their next checkout");
            RowOutcome::InstalledWithoutHook(HookFailure::Failed)
        },
        None => {
            hook_end_wake.arm_deferred();
            tracing::debug!(credential_id = %cid, resource_key = %key, slot,
                "credential refresh hook still runs; the fan-out goes on and settles the row when it ends");
            RowOutcome::Deferred {
                drain_timed_out: false,
                observation_timed_out: false,
            }
        },
    }
}

/// Why a targeted reconciliation scan runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanHint {
    /// The credential's material was refreshed: context-less bindings also
    /// receive the legacy refresh hook.
    Refreshed,
    /// The credential's availability may have changed (for example it now
    /// needs reauthentication): rows are re-observed only.
    Availability,
}

impl ScanHint {
    /// The hint that covers both `self` and `other`: a refresh dominates.
    pub(crate) fn merge(self, other: Self) -> Self {
        if self == Self::Refreshed || other == Self::Refreshed {
            Self::Refreshed
        } else {
            Self::Availability
        }
    }
}

/// Head-first reconciliation of one row whose installed projection is current
/// (see `ResourceFanoutIndex::reconcile_material`). Decrypts only when the
/// observed material advanced past `installed_epoch` or the head is absent.
/// At the installed material the observed use revision decides: a denial
/// suspends with the revision it was read at, and an `Available` read reopens
/// a suspension it is newer than, or readmits a row whose use revision
/// advanced unobserved.
async fn observe_then_reconcile(
    index: &ResourceFanoutIndex,
    mgr: &crate::Manager,
    managed: std::sync::Arc<dyn crate::registry::ManagedHandle>,
    target: ProjectionTarget<'_>,
    installed_epoch: u64,
    (resolver, observer): (
        &dyn CredentialSlotResolver,
        &dyn nebula_credential::CredentialAvailabilityObserver,
    ),
    projection_permit: tokio::sync::SemaphorePermit<'_>,
) -> RowOutcome {
    use nebula_credential::{CredentialAvailability, CredentialObserveError};

    // Captured before the observation: a suspension landing after it wins.
    let ticket = crate::manager::CredentialGateTicket::new(managed.credential_gate_epoch());
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let observed = tokio::time::timeout(
        Duration::from_secs(30),
        observer.observe_availability(
            target.scope,
            target.credential_id,
            target.credential_key.clone(),
            cancel,
        ),
    )
    .await;
    let cid = target.credential_id;
    let binding = target.binding;
    let observation = match observed {
        Ok(Ok(observation)) => observation,
        // No live head: project, so a durable tombstone takes the revoke path.
        Ok(Err(CredentialObserveError::Absent)) => {
            return project_and_refresh(index, mgr, managed, target, resolver, projection_permit)
                .await;
        },
        // An outage or a slow store decides nothing about safety: no gate
        // change (the strict per-acquire read is a separate contract).
        Ok(Err(error)) => {
            tracing::warn!(credential_id = %cid, error = %error,
                "credential availability observation failed; row gate unchanged");
            return RowOutcome::Failed {
                drain_timed_out: false,
            };
        },
        Err(_) => {
            tracing::warn!(credential_id = %cid,
                "credential availability observation timed out; row gate unchanged");
            return RowOutcome::TimedOut {
                drain_timed_out: false,
            };
        },
    };
    match observation.availability() {
        CredentialAvailability::Blocked(block) => {
            suspend_row(
                index,
                mgr,
                cid,
                binding,
                &managed,
                block_reason(block),
                Some(crate::CredentialObservedAt::from(&observation)),
            );
        },
        CredentialAvailability::Available if observation.material_epoch() > installed_epoch => {
            return project_and_refresh(index, mgr, managed, target, resolver, projection_permit)
                .await;
        },
        // Usable at the installed material: reopen a suspension, or readmit
        // when the use revision advanced past what the row admitted (a denial
        // interval this scan never saw). Both are decided under the row's
        // gate, so a steady row costs no publication.
        CredentialAvailability::Available if observation.material_epoch() == installed_epoch => {
            match mgr.reopen_published_credential_binding(
                index,
                &cid,
                binding,
                &managed,
                ticket,
                crate::CredentialObservedAt::from(&observation),
            ) {
                Ok(crate::CredentialReopenOutcome::Readmitted) => tracing::info!(
                    credential_id = %cid,
                    resource_key = %binding.resource_key,
                    "credential use revision advanced at the installed material; row readmitted"
                ),
                Ok(outcome) => tracing::debug!(
                    credential_id = %cid,
                    resource_key = %binding.resource_key,
                    ?outcome,
                    "credential usable at the installed material"
                ),
                Err(error) => tracing::warn!(
                    credential_id = %cid,
                    resource_key = %binding.resource_key,
                    error.kind = ?error.kind(),
                    "credential usable again but the row could not be reopened"
                ),
            }
        },
        // An observation older than the installed material, a refresh still
        // in flight, or a future availability: nothing to change.
        _ => {},
    }
    RowOutcome::Success {
        drain_timed_out: false,
    }
}

/// Suspends the pinned row because its credential denies use; failures are
/// logged (the next scan observes again).
fn suspend_row(
    index: &ResourceFanoutIndex,
    mgr: &crate::Manager,
    cid: CredentialId,
    binding: &crate::Bind,
    managed: &std::sync::Arc<dyn crate::registry::ManagedHandle>,
    reason: crate::CredentialUnavailableReason,
    observed: Option<crate::CredentialObservedAt>,
) {
    match mgr.suspend_published_credential_binding(index, &cid, binding, managed, reason, observed)
    {
        Ok(outcome) => tracing::debug!(
            credential_id = %cid,
            resource_key = %binding.resource_key,
            slot = %binding.slot_name,
            ?outcome,
            "credential denies use: row suspension recorded"
        ),
        Err(error) => tracing::warn!(
            credential_id = %cid,
            resource_key = %binding.resource_key,
            slot = %binding.slot_name,
            error.kind = ?error.kind(),
            "credential denies use but the row could not be suspended"
        ),
    }
}

/// The reason a row reports while its credential is blocked.
fn block_reason(block: nebula_credential::CredentialBlock) -> crate::CredentialUnavailableReason {
    match block {
        nebula_credential::CredentialBlock::ReauthRequired => {
            crate::CredentialUnavailableReason::ReauthRequired
        },
        // Revoke in flight, reconciliation required, and any future block.
        _ => crate::CredentialUnavailableReason::OperationBlocked,
    }
}

fn settle_revoke_claim(claim: Option<RevokeAdmissionClaim<'_>>, admission: Option<bool>) {
    match (claim, admission) {
        (None, Some(true)) => {},
        (Some(claim), Some(true)) => claim.accepted(),
        (Some(claim), Some(false)) => claim.retry(),
        (Some(claim), None) => claim.discard(),
        (None, Some(false) | None) => {},
    }
}

fn revoke_tail_outcome(tail: crate::RevokeTail) -> RowOutcome {
    match tail {
        crate::RevokeTail::Done { drain } => RowOutcome::Success {
            drain_timed_out: matches!(drain, crate::SlotDrainOutcome::TimedOut { .. }),
        },
        crate::RevokeTail::HookFailed { drain, .. } => RowOutcome::Failed {
            drain_timed_out: matches!(drain, crate::SlotDrainOutcome::TimedOut { .. }),
        },
        crate::RevokeTail::HookTimedOut { drain } => RowOutcome::TimedOut {
            drain_timed_out: matches!(drain, crate::SlotDrainOutcome::TimedOut { .. }),
        },
        crate::RevokeTail::Deferred { drain, reason } => RowOutcome::Deferred {
            drain_timed_out: matches!(drain, crate::SlotDrainOutcome::TimedOut { .. }),
            observation_timed_out: matches!(reason, crate::SlotDeferralReason::ObservationTimedOut),
        },
        crate::RevokeTail::Abandoned { drain } => RowOutcome::Abandoned {
            drain_timed_out: matches!(drain, crate::SlotDrainOutcome::TimedOut { .. }),
        },
    }
}

async fn refresh_binding(
    index: &ResourceFanoutIndex,
    credential_id: CredentialId,
    mgr: &crate::Manager,
    binding: crate::Bind,
    timeout: Duration,
) -> RowOutcome {
    match mgr
        .refresh_published_credential_binding(index, &credential_id, &binding, timeout, timeout)
        .await
    {
        Ok(crate::SlotDispatchOutcome::Completed { .. }) => RowOutcome::Success {
            drain_timed_out: false,
        },
        Ok(crate::SlotDispatchOutcome::TimedOut { .. }) => RowOutcome::TimedOut {
            drain_timed_out: false,
        },
        Ok(crate::SlotDispatchOutcome::Deferred { reason, .. }) => RowOutcome::Deferred {
            drain_timed_out: false,
            observation_timed_out: matches!(reason, crate::SlotDeferralReason::ObservationTimedOut),
        },
        Ok(crate::SlotDispatchOutcome::Abandoned { .. }) => RowOutcome::Abandoned {
            drain_timed_out: false,
        },
        Err(error) => {
            tracing::warn!(
                credential_id = %credential_id,
                resource_key = %binding.resource_key,
                slot = %binding.slot_name,
                slot_identity = ?binding.slot_identity,
                error = %error,
                "rotation fan-out: per-resource refresh failed; siblings unaffected",
            );
            RowOutcome::Failed {
                drain_timed_out: false,
            }
        },
    }
}

/// Which typed `Manager` slot port the fan-out drives per row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FanoutOp {
    /// `Manager::refresh_slot_for_identity` — credential rotated, fresh
    /// material already resolved and stored by the engine.
    Refresh,
    /// Credential revoked (e.g. lease revoke). Driven as the two-phase port:
    /// synchronous `Manager::taint_slot_for_identity`, then the
    /// cancellation-safe `Manager::drain_and_revoke` tail with queue-owned
    /// hook settlement after admission.
    Revoke,
}

impl FanoutOp {
    /// Stable label for spans/logs (no credential material).
    fn as_str(self) -> &'static str {
        match self {
            FanoutOp::Refresh => "refresh",
            FanoutOp::Revoke => "revoke",
        }
    }
}

/// Per-row fan-out result (one [`Bind`](super::index::Bind) → exactly one of these).
#[derive(Debug, Clone, Copy)]
enum RowOutcome {
    Success {
        drain_timed_out: bool,
    },
    Failed {
        drain_timed_out: bool,
    },
    TimedOut {
        drain_timed_out: bool,
    },
    Deferred {
        drain_timed_out: bool,
        observation_timed_out: bool,
    },
    Abandoned {
        drain_timed_out: bool,
    },
    /// The new material is installed, but its hook ended this way. Counted
    /// under the failure it names; the row needs no further dispatch.
    InstalledWithoutHook(HookFailure),
}

/// How a refresh hook that did not succeed ended.
#[derive(Debug, Clone, Copy)]
enum HookFailure {
    Failed,
    TimedOut,
    Abandoned,
}

impl RowOutcome {
    /// Whether the row holds the new material and saw its hook end.
    const fn is_settled(self) -> bool {
        matches!(self, Self::Success { .. } | Self::InstalledWithoutHook(_))
    }
}

fn summarize_row_outcomes(outcomes: impl IntoIterator<Item = RowOutcome>) -> RotationOutcome {
    let mut summary = RotationOutcome::default();
    for outcome in outcomes {
        match outcome {
            RowOutcome::Success { drain_timed_out } => {
                summary.success += 1;
                summary.drain_timed_out += usize::from(drain_timed_out);
            },
            RowOutcome::Failed { drain_timed_out } => {
                summary.failed += 1;
                summary.drain_timed_out += usize::from(drain_timed_out);
            },
            RowOutcome::TimedOut { drain_timed_out } => {
                summary.timed_out += 1;
                summary.drain_timed_out += usize::from(drain_timed_out);
            },
            RowOutcome::Deferred {
                drain_timed_out,
                observation_timed_out,
            } => {
                summary.deferred += 1;
                summary.drain_timed_out += usize::from(drain_timed_out);
                summary.observation_timed_out += usize::from(observation_timed_out);
            },
            RowOutcome::Abandoned { drain_timed_out } => {
                summary.abandoned += 1;
                summary.drain_timed_out += usize::from(drain_timed_out);
            },
            RowOutcome::InstalledWithoutHook(failure) => {
                summary.installed_without_hook += 1;
                match failure {
                    HookFailure::Failed => summary.failed += 1,
                    HookFailure::TimedOut => summary.timed_out += 1,
                    HookFailure::Abandoned => summary.abandoned += 1,
                }
            },
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::{HookFailure, RowOutcome, summarize_row_outcomes};

    #[test]
    fn a_bad_hook_end_is_counted_and_leaves_the_row_settled() {
        let bad_ends = [
            HookFailure::Failed,
            HookFailure::TimedOut,
            HookFailure::Abandoned,
        ]
        .map(RowOutcome::InstalledWithoutHook);
        let outcome = summarize_row_outcomes(bad_ends);

        assert_eq!(outcome.failed, 1);
        assert_eq!(outcome.timed_out, 1);
        assert_eq!(outcome.abandoned, 1);
        assert_eq!(outcome.dispatched(), 3);
        assert!(outcome.is_settled());

        let undelivered = RowOutcome::Failed {
            drain_timed_out: false,
        };
        let outcome = summarize_row_outcomes(bad_ends.into_iter().chain([undelivered]));
        assert!(!outcome.is_settled());
    }

    #[test]
    fn mixed_completed_and_deferred_rows_are_counted_separately() {
        let outcome = summarize_row_outcomes([
            RowOutcome::Success {
                drain_timed_out: true,
            },
            RowOutcome::Deferred {
                drain_timed_out: true,
                observation_timed_out: true,
            },
            RowOutcome::Abandoned {
                drain_timed_out: true,
            },
        ]);

        assert_eq!(outcome.success, 1);
        assert_eq!(outcome.deferred, 1);
        assert_eq!(outcome.abandoned, 1);
        assert_eq!(outcome.drain_timed_out, 3);
        assert_eq!(outcome.observation_timed_out, 1);
        assert_eq!(outcome.failed, 0);
        assert_eq!(outcome.timed_out, 0);
        assert_eq!(outcome.dispatched(), 3);
    }
}
