//! What is stored of a workflow: what was saved last, and what starts use.

use nebula_storage_port::{
    Scope, StorageError,
    dto::{WorkflowRecord, WorkflowVersionRecord},
    store::WorkflowVersionStore,
};
use nebula_workflow::WorkflowDefinition;

/// A workflow with the versions that somebody can ask for.
#[derive(Debug)]
pub(crate) struct StoredWorkflow {
    /// What a save or an activation has to name to replace nothing unseen.
    pub(crate) revision: u64,
    /// The version that was saved last.
    pub(crate) saved: WorkflowVersionRecord,
    /// The published version, if `saved` is a draft beside it.
    published: Option<WorkflowVersionRecord>,
}

impl StoredWorkflow {
    /// Read the versions of `row`, or `None` if it has none. The definitions
    /// are in the current document format. One that cannot be moved there is
    /// returned as it is stored, so that its author can still open and correct
    /// it.
    pub(crate) async fn read(
        versions: &dyn WorkflowVersionStore,
        scope: &Scope,
        row: &WorkflowRecord,
    ) -> Result<Option<Self>, StorageError> {
        let Some(mut saved) = versions.get_latest(scope, &row.id).await? else {
            return Ok(None);
        };
        let mut published = if saved.published {
            None
        } else {
            versions.get_published(scope, &row.id).await?
        };
        // Somebody has activated the draft between the two reads.
        if let Some(newer) = published.take_if(|version| version.number > saved.number) {
            saved = newer;
        }
        for version in [Some(&mut saved), published.as_mut()].into_iter().flatten() {
            if let Err(error) = nebula_workflow::upgrade_document(&mut version.definition) {
                tracing::warn!(workflow_id = %row.id, %error, "stored workflow keeps its old format");
            }
        }
        Ok(Some(Self {
            // A version has the number of the revision that it makes. One that
            // is newer than `row` was written after `row` was read.
            revision: row.version.max(saved.number.into()),
            saved,
            published,
        }))
    }

    /// The version that starts use, unless the workflow is turned off.
    pub(crate) fn activated(&self) -> Option<&WorkflowVersionRecord> {
        let published = self.published.as_ref().unwrap_or(&self.saved);
        published.activation.is_some().then_some(published)
    }

    /// Whether the saved version is another workflow than the activated one.
    pub(crate) fn has_draft(&self) -> bool {
        self.activated().is_some_and(|activated| {
            activated.number != self.saved.number && !is_the_same(activated, &self.saved)
        })
    }

    /// The workflow after `definition` was saved over it. An activated version
    /// stays in use, with a draft beside it.
    pub(crate) fn with_saved(self, definition: serde_json::Value) -> Self {
        let is_active = self.activated().is_some();
        let revision = self.revision + 1;
        let saved = WorkflowVersionRecord {
            activation: None,
            workflow_id: self.saved.workflow_id.clone(),
            number: u32::try_from(revision).unwrap_or(u32::MAX),
            published: !is_active,
            pinned: false,
            definition,
        };
        Self {
            revision,
            saved,
            published: is_active.then(|| self.published.unwrap_or(self.saved)),
        }
    }
}

/// Whether two versions say the same, however they are written. An activation
/// writes out what the author left to a default.
fn is_the_same(one: &WorkflowVersionRecord, other: &WorkflowVersionRecord) -> bool {
    let read = |version: &WorkflowVersionRecord| {
        WorkflowDefinition::from_document(version.definition.clone()).ok()
    };
    let (Some(one), Some(mut other)) = (read(one), read(other)) else {
        return one.definition == other.definition;
    };
    other.updated_at = one.updated_at;
    one == other
}

#[cfg(test)]
mod tests {
    use nebula_storage::inmem::{InMemoryWorkflowStore, InMemoryWorkflowVersionStore};
    use nebula_storage_port::store::WorkflowStore;
    use serde_json::json;

    use super::*;

    /// The row and the versions are read one after the other.
    #[tokio::test]
    async fn a_save_between_the_reads_gives_its_own_revision() {
        let versions = InMemoryWorkflowVersionStore::new();
        let workflows = InMemoryWorkflowStore::new_with_versions(
            &versions,
            &nebula_storage::inmem::InMemoryExecutionStore::new(),
        );
        let scope = Scope::new("ws", "org");
        let row = |version| WorkflowRecord {
            id: "wf".to_owned(),
            scope: scope.clone(),
            version,
            slug: "wf".to_owned(),
        };
        let version = |number| WorkflowVersionRecord {
            activation: None,
            workflow_id: "wf".to_owned(),
            number,
            published: true,
            pinned: false,
            definition: json!({ "saved": number }),
        };
        for (number, expected) in [(1, None), (2, Some(1))] {
            workflows
                .save_with_version(&scope, row(number.into()), version(number), expected)
                .await
                .unwrap();
        }

        let read_earlier = row(1);
        let stored = StoredWorkflow::read(&versions, &scope, &read_earlier).await;
        let stored = stored.unwrap().unwrap();
        assert_eq!(stored.revision, 2);
        assert_eq!(stored.saved.definition["saved"], 2);
    }
}
