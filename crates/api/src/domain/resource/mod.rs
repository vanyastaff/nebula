//! Resource domain — workspace resource catalog (config-CRUD + read-only
//! runtime status).
//!
//! Self-contained per domain-module layout: HTTP handlers ([`handler`]) and
//! request/response DTOs ([`dto`]) live together; the live route table is
//! assembled in [`crate::domain::workspace`] (tenant-prefix nesting) on an
//! `OpenApiRouter` so served paths and the published OpenAPI spec share one
//! source of truth (stub-endpoint policy).
//!
//! The implemented surface is config-CRUD over the persisted resource
//! *definitions* (`list`/`get`/`create`/`update` (CAS)/`delete` (soft)),
//! the stored settings for whoever may change them
//! ([`handler::get_resource_config`]) and a **read-only** runtime-status
//! projection ([`handler::get_resource_status`]) with the reason of a failed
//! one ([`handler::get_resource_failures`]). Resource lifecycle
//! (acquire/refresh/revoke/drain/reload) is engine-owned and is
//! intentionally NOT exposed over HTTP — there is deliberately no
//! acquire/release/drain route (INTEGRATION_MODEL integration seam.1). These endpoints
//! are real (no stub-endpoint policy 501 stub).

pub mod dto;
pub mod handler;
