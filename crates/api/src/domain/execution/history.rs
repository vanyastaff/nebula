//! Execution history: query-string parsing and the port-to-wire projection.

use chrono::{DateTime, Utc};
use nebula_core::{ExecutionId, WorkflowId};
use nebula_storage_port::{
    ExecutionHistoryCursor, ExecutionHistoryPage, ExecutionHistoryPageSize, ExecutionHistoryQuery,
    ExecutionListingStatus, ExecutionStatusSet,
};

use super::dto::{
    ExecutionHistoryParams, ExecutionStatus, ExecutionSummary, ListExecutionsResponse,
};
use crate::{
    domain::paging::{self, Cursor, invalid, rfc3339},
    error::ApiError,
};

/// Translate query parameters into a store query.
///
/// `route_workflow` is the workflow a workflow-scoped route fixes; a
/// `workflow_id` parameter must then be absent or name the same workflow.
///
/// # Errors
/// [`ApiError::Validation`] naming the offending parameter, with the accepted
/// form in `expected`.
pub(crate) fn history_query(
    params: &ExecutionHistoryParams,
    route_workflow: Option<&str>,
) -> Result<ExecutionHistoryQuery, ApiError> {
    let mut query = ExecutionHistoryQuery::new()
        .with_page_size(paging::page_size(
            params.limit,
            ExecutionHistoryPageSize::new,
        )?)
        .with_statuses(
            params
                .status
                .as_deref()
                .map_or(Ok(ExecutionStatusSet::ALL), status_set)?,
        );

    let route_workflow = route_workflow.map(workflow_id).transpose()?;
    let filter_workflow = params.workflow_id.as_deref().map(workflow_id).transpose()?;
    match (route_workflow, filter_workflow) {
        (Some(route), Some(filter)) if route != filter => {
            return Err(invalid(
                "conflicting_workflow_id",
                "workflow_id differs from the workflow in the path",
                &route.to_string(),
                &filter.to_string(),
            ));
        },
        (route, filter) => {
            if let Some(workflow) = route.or(filter) {
                query = query.with_workflow(workflow.to_string());
            }
        },
    }

    let after = params
        .created_after
        .as_deref()
        .map(|raw| instant("created_after", raw))
        .transpose()?;
    let before = params
        .created_before
        .as_deref()
        .map(|raw| instant("created_before", raw))
        .transpose()?;
    if let (Some(after), Some(before)) = (after, before)
        && after >= before
    {
        return Err(invalid(
            "empty_time_range",
            "created_after must be earlier than created_before",
            "created_after < created_before",
            "created_after >= created_before",
        ));
    }
    if let Some(after) = after {
        query = query.with_created_after(after);
    }
    if let Some(before) = before {
        query = query.with_created_before(before);
    }

    if let Some(token) = params.cursor.as_deref() {
        let after: Cursor<ExecutionId> = token.parse()?;
        query = query.with_cursor(ExecutionHistoryCursor::new(after.at, after.id.to_string()));
    }
    Ok(query)
}

/// Project a store page onto the wire.
///
/// # Errors
/// [`ApiError::Internal`] if the next cursor cannot be encoded.
pub(crate) fn history_response(
    page: ExecutionHistoryPage,
) -> Result<ListExecutionsResponse, ApiError> {
    let next_cursor = page
        .next_cursor
        .as_ref()
        .map(|cursor| {
            Cursor {
                at: cursor.created_at(),
                id: cursor.id(),
            }
            .encode()
        })
        .transpose()?;
    Ok(ListExecutionsResponse {
        has_more: next_cursor.is_some(),
        next_cursor,
        items: page
            .items
            .into_iter()
            .map(|summary| ExecutionSummary {
                id: summary.id,
                workflow_id: summary.workflow_id,
                status: wire_status(summary.status),
                created_at: rfc3339(summary.created_at),
                started_at: summary.started_at.map(rfc3339),
                finished_at: summary.finished_at.map(rfc3339),
                updated_at: rfc3339(summary.updated_at),
            })
            .collect(),
    })
}

fn workflow_id(raw: &str) -> Result<WorkflowId, ApiError> {
    paging::id_filter("workflow_id", "wf", raw)
}

/// A comma-separated status list; an empty list means every status.
fn status_set(raw: &str) -> Result<ExecutionStatusSet, ApiError> {
    let statuses = raw
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(|token| {
            token.parse::<ExecutionListingStatus>().map_err(|_| {
                invalid(
                    "invalid_status",
                    "status lists an unknown execution status",
                    &ExecutionStatusSet::ALL
                        .iter()
                        .map(ExecutionListingStatus::as_str)
                        .collect::<Vec<_>>()
                        .join(","),
                    token,
                )
            })
        })
        .collect::<Result<ExecutionStatusSet, ApiError>>()?;
    Ok(if statuses.is_empty() {
        ExecutionStatusSet::ALL
    } else {
        statuses
    })
}

fn instant(parameter: &'static str, raw: &str) -> Result<DateTime<Utc>, ApiError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|instant| instant.with_timezone(&Utc))
        .map_err(|_| {
            invalid(
                "invalid_timestamp",
                &format!("{parameter} is not an RFC 3339 timestamp"),
                "RFC 3339, e.g. 2026-10-05T12:00:00Z",
                raw,
            )
        })
}

/// Exhaustive by design: a new listing status must get a wire spelling.
pub(super) const fn wire_status(status: ExecutionListingStatus) -> ExecutionStatus {
    match status {
        ExecutionListingStatus::Created => ExecutionStatus::Created,
        ExecutionListingStatus::Running => ExecutionStatus::Running,
        ExecutionListingStatus::Paused => ExecutionStatus::Paused,
        ExecutionListingStatus::Cancelling => ExecutionStatus::Cancelling,
        ExecutionListingStatus::Completed => ExecutionStatus::Completed,
        ExecutionListingStatus::Failed => ExecutionStatus::Failed,
        ExecutionListingStatus::Cancelled => ExecutionStatus::Cancelled,
        ExecutionListingStatus::TimedOut => ExecutionStatus::TimedOut,
    }
}

#[cfg(test)]
mod tests {
    use nebula_storage_port::MicrosInstant;

    use super::*;
    use crate::domain::paging::tests::error_code;

    fn params() -> ExecutionHistoryParams {
        ExecutionHistoryParams::default()
    }

    #[test]
    fn status_list_parses_names_the_bad_token_and_empty_means_all() {
        assert_eq!(
            status_set("failed, timed_out,,").unwrap(),
            ExecutionStatusSet::from([
                ExecutionListingStatus::Failed,
                ExecutionListingStatus::TimedOut
            ])
        );
        assert_eq!(status_set(" , ").unwrap(), ExecutionStatusSet::ALL);
        match status_set("failed,exploded").unwrap_err() {
            ApiError::Validation { errors, .. } => {
                assert_eq!(errors[0].code, "invalid_status");
                assert_eq!(errors[0].actual.as_deref(), Some("exploded"));
            },
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn timestamps_must_be_rfc3339() {
        let mut bad = params();
        bad.created_after = Some("yesterday".into());
        assert_eq!(
            error_code(history_query(&bad, None).unwrap_err()),
            "invalid_timestamp"
        );

        let mut good = params();
        good.created_after = Some("2026-10-05T12:00:00+02:00".into());
        let query = history_query(&good, None).unwrap();
        assert_eq!(
            query.created_after(),
            Some(MicrosInstant::floor(
                "2026-10-05T10:00:00Z".parse().unwrap()
            ))
        );
    }

    #[test]
    fn an_empty_creation_range_is_rejected() {
        let mut range = params();
        range.created_after = Some("2026-10-05T12:00:00Z".into());
        range.created_before = Some("2026-10-05T12:00:00Z".into());
        assert_eq!(
            error_code(history_query(&range, None).unwrap_err()),
            "empty_time_range"
        );
    }

    #[test]
    fn workflow_filter_must_agree_with_the_route() {
        let route = WorkflowId::new().to_string();
        let mut same = params();
        same.workflow_id = Some(route.clone());
        assert_eq!(
            history_query(&same, Some(&route)).unwrap().workflow_id(),
            Some(route.as_str())
        );

        let mut other = params();
        other.workflow_id = Some(WorkflowId::new().to_string());
        assert_eq!(
            error_code(history_query(&other, Some(&route)).unwrap_err()),
            "conflicting_workflow_id"
        );

        let mut malformed = params();
        malformed.workflow_id = Some("not-a-workflow".into());
        assert_eq!(
            error_code(history_query(&malformed, None).unwrap_err()),
            "invalid_workflow_id"
        );
    }

    #[test]
    fn every_listing_status_has_the_same_wire_name() {
        for status in ExecutionListingStatus::ALL {
            assert_eq!(
                serde_json::to_value(wire_status(status)).unwrap(),
                serde_json::json!(status.as_str())
            );
        }
    }
}
