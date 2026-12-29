//! PAT scope vocabulary and parsing.

use std::collections::BTreeSet;

use nebula_core::Permission;
use thiserror::Error;

use crate::access::Grant;

/// Scope string that grants complete API access to a PAT.
pub const FULL_ACCESS_SCOPE: &str = "full_access";

/// Placeholder scope for core permissions that are not part of this API scope vocabulary.
pub const UNSUPPORTED_PERMISSION_SCOPE: &str = "__unsupported_permission__";

/// Error returned when parsing API access scopes.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ScopeParseError {
    /// No scopes were supplied.
    #[error("at least one scope is required")]
    Empty,
    /// The scope is not in the supported API vocabulary.
    #[error("unknown scope {0}")]
    Unknown(String),
    /// `full_access` cannot be combined with any other scope.
    #[error("{FULL_ACCESS_SCOPE} cannot be combined with other scopes")]
    FullAccessMixed,
}

/// Return the canonical API scope string for `permission`.
///
/// Permissions not included in the PAT scope vocabulary map to
/// [`UNSUPPORTED_PERMISSION_SCOPE`].
#[must_use]
pub fn permission_scope(permission: Permission) -> &'static str {
    match permission {
        Permission::WorkflowRead => "workflows:read",
        Permission::WorkflowWrite => "workflows:write",
        Permission::WorkflowDelete => "workflows:delete",
        Permission::WorkflowExecute => "workflows:execute",
        Permission::ExecutionRead => "executions:read",
        Permission::ExecutionCancel => "executions:cancel",
        Permission::ExecutionTerminate => "executions:terminate",
        Permission::ExecutionRestart => "executions:restart",
        Permission::ExecutionAnswer => "executions:answer",
        Permission::CredentialRead => "credentials:read",
        Permission::CredentialWrite => "credentials:write",
        Permission::CredentialDelete => "credentials:delete",
        // Mintable on purpose, and load-bearing rather than cosmetic. A PAT
        // carries a permission set, never a workspace role: `require_permission`
        // checks the tenant role *and* the auth grant, so minting this scope
        // grants nothing on its own. The tenant check is against the *effective*
        // workspace role, so an org admin reaches the permission without
        // workspace membership. The mapping has to exist all the same, because
        // `protected()` asserts a non-`UNSUPPORTED` scope at router
        // construction — a reconcile route panics without it. Session-only is
        // not expressible in this grant model.
        Permission::CredentialReconcile => "credentials:reconcile",
        Permission::CredentialHosts => "credentials:hosts",
        Permission::ResourceRead => "resources:read",
        Permission::ResourceWrite => "resources:write",
        Permission::ResourceDelete => "resources:delete",
        Permission::WorkspaceMemberRead => "workspace_members:read",
        Permission::WorkspaceMemberManage => "workspace_members:manage",
        Permission::MemberRead => "members:read",
        Permission::MemberInvite => "members:invite",
        Permission::MemberRemove => "members:remove",
        Permission::OrgRead => "orgs:read",
        Permission::OrgUpdate => "orgs:update",
        Permission::OrgDelete => "orgs:delete",
        Permission::ServiceAccountManage => "service_accounts:manage",
        _ => UNSUPPORTED_PERMISSION_SCOPE,
    }
}

/// Parse a canonical API scope string into a core permission.
pub fn permission_from_scope(scope: &str) -> Result<Permission, ScopeParseError> {
    match scope {
        "workflows:read" => Ok(Permission::WorkflowRead),
        "workflows:write" => Ok(Permission::WorkflowWrite),
        "workflows:delete" => Ok(Permission::WorkflowDelete),
        "workflows:execute" => Ok(Permission::WorkflowExecute),
        "executions:read" => Ok(Permission::ExecutionRead),
        "executions:cancel" => Ok(Permission::ExecutionCancel),
        "executions:terminate" => Ok(Permission::ExecutionTerminate),
        "executions:restart" => Ok(Permission::ExecutionRestart),
        "executions:answer" => Ok(Permission::ExecutionAnswer),
        "credentials:read" => Ok(Permission::CredentialRead),
        "credentials:write" => Ok(Permission::CredentialWrite),
        "credentials:delete" => Ok(Permission::CredentialDelete),
        "credentials:reconcile" => Ok(Permission::CredentialReconcile),
        "credentials:hosts" => Ok(Permission::CredentialHosts),
        "resources:read" => Ok(Permission::ResourceRead),
        "resources:write" => Ok(Permission::ResourceWrite),
        "resources:delete" => Ok(Permission::ResourceDelete),
        "workspace_members:read" => Ok(Permission::WorkspaceMemberRead),
        "workspace_members:manage" => Ok(Permission::WorkspaceMemberManage),
        "members:read" => Ok(Permission::MemberRead),
        "members:invite" => Ok(Permission::MemberInvite),
        "members:remove" => Ok(Permission::MemberRemove),
        "orgs:read" => Ok(Permission::OrgRead),
        "orgs:update" => Ok(Permission::OrgUpdate),
        "orgs:delete" => Ok(Permission::OrgDelete),
        "service_accounts:manage" => Ok(Permission::ServiceAccountManage),
        unknown => Err(ScopeParseError::Unknown(unknown.to_owned())),
    }
}

/// Parse PAT scope strings into an effective API access grant.
pub fn parse_pat_grant(scopes: &[String]) -> Result<Grant, ScopeParseError> {
    if scopes.is_empty() {
        return Err(ScopeParseError::Empty);
    }

    let has_full_access = scopes.iter().any(|scope| scope == FULL_ACCESS_SCOPE);
    if has_full_access {
        return if scopes.len() == 1 {
            Ok(Grant::PatFullAccess)
        } else {
            Err(ScopeParseError::FullAccessMixed)
        };
    }

    scopes
        .iter()
        .map(|scope| permission_from_scope(scope))
        .collect::<Result<BTreeSet<_>, _>>()
        .map(Grant::PatScoped)
}

/// Validate PAT scope strings for a new token request.
pub fn validate_new_pat_scopes(scopes: &[String]) -> Result<(), ScopeParseError> {
    parse_pat_grant(scopes).map(|_| ())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use nebula_core::Permission;

    use super::{
        FULL_ACCESS_SCOPE, ScopeParseError, parse_pat_grant, permission_from_scope,
        permission_scope, validate_new_pat_scopes,
    };
    use crate::access::Grant;

    #[test]
    fn parses_pat_grant_from_permission_scopes() {
        assert_eq!(
            parse_pat_grant(&[
                "workflows:read".to_string(),
                "executions:cancel".to_string(),
                "resources:write".to_string(),
                "members:read".to_string(),
            ]),
            Ok(Grant::PatScoped(BTreeSet::from([
                Permission::WorkflowRead,
                Permission::ExecutionCancel,
                Permission::ResourceWrite,
                Permission::MemberRead,
            ])))
        );
    }

    #[test]
    fn full_access_scope_alone_grants_full_pat_access() {
        assert_eq!(
            parse_pat_grant(&[FULL_ACCESS_SCOPE.to_string()]),
            Ok(Grant::PatFullAccess)
        );
    }

    #[test]
    fn duplicate_scopes_collapse() {
        assert_eq!(
            parse_pat_grant(&["workflows:read".to_string(), "workflows:read".to_string(),]),
            Ok(Grant::PatScoped(BTreeSet::from([Permission::WorkflowRead])))
        );
    }

    #[test]
    fn rejects_empty_unknown_and_mixed_full_access_scopes() {
        assert_eq!(parse_pat_grant(&[]), Err(ScopeParseError::Empty));
        assert_eq!(
            parse_pat_grant(&["bogus".to_string()]),
            Err(ScopeParseError::Unknown("bogus".to_string()))
        );
        assert_eq!(
            parse_pat_grant(&[FULL_ACCESS_SCOPE.to_string(), "workflows:read".to_string(),]),
            Err(ScopeParseError::FullAccessMixed)
        );
    }

    #[test]
    fn validation_matches_parser_errors_without_returning_grant() {
        assert_eq!(validate_new_pat_scopes(&["orgs:read".to_string()]), Ok(()));
        assert_eq!(validate_new_pat_scopes(&[]), Err(ScopeParseError::Empty));
    }

    #[test]
    fn maps_representative_permissions_to_scope_strings() {
        assert_eq!(
            permission_scope(Permission::WorkflowExecute),
            "workflows:execute"
        );
        assert_eq!(
            permission_scope(Permission::CredentialDelete),
            "credentials:delete"
        );
        assert_eq!(
            permission_scope(Permission::ResourceDelete),
            "resources:delete"
        );
        assert_eq!(
            permission_scope(Permission::ServiceAccountManage),
            "service_accounts:manage"
        );
        assert_eq!(
            permission_scope(Permission::WorkspaceMemberRead),
            "workspace_members:read"
        );
    }

    #[test]
    fn credential_reconciliation_scope_is_mapped_deliberately() {
        // Both directions: a variant that nobody maps here is silently
        // unmintable for PAT clients while staying reachable in-process.
        assert_eq!(
            permission_scope(Permission::CredentialReconcile),
            "credentials:reconcile"
        );
        assert_eq!(
            permission_from_scope("credentials:reconcile"),
            Ok(Permission::CredentialReconcile)
        );
    }

    #[test]
    fn the_scope_for_the_hosts_of_a_credential_is_mapped_both_ways() {
        assert_eq!(
            permission_scope(Permission::CredentialHosts),
            "credentials:hosts"
        );
        assert_eq!(
            permission_from_scope("credentials:hosts"),
            Ok(Permission::CredentialHosts)
        );
    }

    #[test]
    fn maps_scope_strings_to_permissions() {
        assert_eq!(
            permission_from_scope("workflows:write"),
            Ok(Permission::WorkflowWrite)
        );
        assert_eq!(
            permission_from_scope("executions:terminate"),
            Ok(Permission::ExecutionTerminate)
        );
        assert_eq!(
            permission_from_scope("members:remove"),
            Ok(Permission::MemberRemove)
        );
        assert_eq!(
            permission_from_scope(FULL_ACCESS_SCOPE),
            Err(ScopeParseError::Unknown(FULL_ACCESS_SCOPE.to_string()))
        );
    }
}
