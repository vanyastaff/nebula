//! What happens to a workflow whose slots hold nothing it can run with.

use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

use nebula_plugin::PlanBindingRequirement;

use super::*;
use crate::{SlotFault, UnfilledSlot, UnfilledSlots, WorkflowActivationError};

/// Answers for each slot in turn, and fills those it has no answer for.
#[derive(Default)]
struct Workspace {
    faults: Vec<Option<SlotFault>>,
    failure: Option<BindingResolutionError>,
    /// Slots that the answer leaves out without a word.
    forgotten: usize,
    asked: AtomicUsize,
}

impl Workspace {
    fn with(faults: &[Option<SlotFault>]) -> Arc<Self> {
        Arc::new(Self {
            faults: faults.to_vec(),
            ..Self::default()
        })
    }

    fn failing(failure: BindingResolutionError) -> Arc<Self> {
        Arc::new(Self {
            failure: Some(failure),
            ..Self::default()
        })
    }
}

impl ExecutionBindingResolver for Workspace {
    fn resolve<'a>(
        &'a self,
        _scope: &'a Scope,
        requirements: &'a [PlanBindingRequirement],
    ) -> crate::BindingResolutionFuture<'a> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let unfilled = requirements
            .iter()
            .zip(&self.faults)
            .filter_map(|(slot, fault)| fault.map(|fault| UnfilledSlot::new(slot.clone(), fault)))
            .collect();
        let answer = match (&self.failure, UnfilledSlots::new(unfilled)) {
            (Some(failure), _) => Err(failure.clone()),
            (None, Some(slots)) => Err(BindingResolutionError::Unfilled(slots)),
            (None, None) => Ok(ExecutionBindingManifestV2::new(
                requirements.iter().skip(self.forgotten).map(|requirement| {
                    let nebula_plugin::PlanBindingSite::Node(node) = requirement.site() else {
                        panic!("the fixture has no triggers");
                    };
                    client(node.clone(), nebula_core::ResourceId::new())
                }),
            )
            .unwrap()),
        };
        Box::pin(std::future::ready(answer))
    }
}

fn node(id: &str) -> NodeDefinition {
    NodeDefinition::new(id.parse().unwrap(), id, "start", "resource_bound").unwrap()
}

fn workflow(nodes: &[NodeDefinition]) -> WorkflowDefinition {
    nodes
        .iter()
        .cloned()
        .fold(WorkflowBuilder::new("Slots"), WorkflowBuilder::add_node)
        .build()
        .unwrap()
}

/// Code, place, what the slot takes, what it holds, rule and its text.
fn places(error: &WorkflowActivationError) -> Vec<[String; 6]> {
    let WorkflowActivationError::Refused(faults) = error else {
        panic!("the definition is refused, not {error:?}");
    };
    described(&faults.activation_diagnostics())
}

fn described(diagnostics: &[ActivationDiagnostic]) -> Vec<[String; 6]> {
    diagnostics
        .iter()
        .map(|it| {
            [
                it.code(),
                it.path(),
                it.expected(),
                it.actual(),
                it.rule().map_or("", |rule| rule.code()),
                it.rule().map_or("", |rule| rule.message()),
            ]
            .map(str::to_owned)
        })
        .collect()
}

#[tokio::test]
async fn activation_names_every_slot_and_publishes_nothing() {
    let definition = workflow(&[node("one"), node("two"), node("three"), node("four")]);
    let fixture = Fixture::new_with(frozen_with_resource_bound_action(), definition).await;
    let published = async || {
        let id = fixture.definition.id.to_string();
        fixture
            .versions
            .list(&fixture.scope, &id)
            .await
            .unwrap()
            .len()
    };
    assert_eq!(published().await, 1, "the fixture activated it once");

    // The compiler sorts the nodes: four, one, three, two.
    let workspace = Workspace::with(&[
        Some(SlotFault::Incompatible),
        Some(SlotFault::Empty),
        Some(SlotFault::Ambiguous),
        Some(SlotFault::NotFound),
    ]);
    let service = fixture.activation().with_binding_resolver(workspace);
    let expected = [
        (
            "AMBIGUOUS",
            "three",
            "<several>",
            "ambiguous",
            "several resources have the name of the slot",
        ),
        (
            "EMPTY",
            "one",
            "<missing>",
            "required",
            "no resource is chosen",
        ),
        (
            "INCOMPATIBLE",
            "four",
            "<incompatible>",
            "incompatible",
            "the chosen resource does not fit the slot",
        ),
        (
            "NOT_FOUND",
            "two",
            "<missing>",
            "not_found",
            "the chosen resource does not exist",
        ),
    ]
    .map(|(code, node, holds, rule, message)| {
        [
            format!("WORKFLOW_SLOT:{code}"),
            format!("/nodes/{node}/slot_bindings/client"),
            "start.client".to_owned(),
            holds.to_owned(),
            rule.to_owned(),
            message.to_owned(),
        ]
    });

    let (id, definition) = (fixture.definition.id, &fixture.definition);
    let refused = service
        .activate(&fixture.scope, id, 2, definition.clone())
        .await
        .unwrap_err();
    assert_eq!(places(&refused), expected);
    let checked = service
        .validate_definition(&fixture.scope, definition)
        .await
        .unwrap_err();
    assert_eq!(
        places(&checked),
        expected,
        "a check says what an activation does"
    );
    assert_eq!(published().await, 1);

    let filled = fixture
        .activation()
        .with_binding_resolver(Workspace::with(&[]));
    filled
        .validate_definition(&fixture.scope, definition)
        .await
        .unwrap();
    filled
        .activate(&fixture.scope, id, 2, definition.clone())
        .await
        .unwrap();
    assert_eq!(published().await, 2);
}

#[tokio::test]
async fn what_the_compiler_refuses_is_told_together_with_the_slots() {
    let fixture = Fixture::new().await;
    let registry = frozen_with_resource_bound_action();
    let service = |workspace: Arc<Workspace>| {
        WorkflowActivationService::new(
            fixture.workflows.clone(),
            fixture.versions.clone(),
            registry.clone(),
            PlanFlavorRevisionInstaller::new(Arc::new(fixture.executions.plan_flavor_catalog())),
            Arc::new(FixedClock),
        )
        .with_binding_resolver(workspace)
    };
    let absent = NodeDefinition::new(node_key!("absent"), "Absent", "start", "no_such").unwrap();
    let broken = workflow(&[absent, node("one")]);
    let codes = |error: &WorkflowActivationError| {
        let places = places(error);
        places
            .into_iter()
            .map(|[code, path, ..]| format!("{code} {path}"))
            .collect::<Vec<_>>()
    };
    let missing = "PLUGIN_PLAN_GRAPH_V1:MISSING_ACTION /nodes/absent/action_key";

    let error = service(Workspace::with(&[Some(SlotFault::Empty)]))
        .validate_definition(&fixture.scope, &broken)
        .await
        .unwrap_err();
    assert_eq!(
        codes(&error),
        [
            missing,
            "WORKFLOW_SLOT:EMPTY /nodes/one/slot_bindings/client"
        ]
    );

    // An outage does not hide what is known to be wrong.
    let error = service(Workspace::failing(BindingResolutionError::Unavailable))
        .validate_definition(&fixture.scope, &broken)
        .await
        .unwrap_err();
    assert_eq!(codes(&error), [missing]);
}

#[tokio::test]
async fn slots_that_cannot_be_looked_up_are_not_called_empty() {
    let definition = workflow(&[node("one")]);
    let fixture = Fixture::new_with(frozen_with_resource_bound_action(), definition).await;
    for failure in [
        BindingResolutionError::Unavailable,
        BindingResolutionError::InvalidManifest,
    ] {
        let service = fixture
            .activation()
            .with_binding_resolver(Workspace::failing(failure.clone()));
        let error = service
            .validate_definition(&fixture.scope, &fixture.definition)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, WorkflowActivationError::BindingResolution(it) if *it == failure),
            "{error:?}"
        );
    }
}

#[tokio::test]
async fn an_answer_that_leaves_a_slot_out_is_not_believed() {
    let definition = workflow(&[node("one"), node("two")]);
    let fixture = Fixture::new_with(frozen_with_resource_bound_action(), definition).await;
    let forgetful = Arc::new(Workspace {
        forgotten: 1,
        ..Workspace::default()
    });
    let checked = fixture
        .activation()
        .with_binding_resolver(forgetful.clone())
        .validate_definition(&fixture.scope, &fixture.definition)
        .await
        .unwrap_err();
    let started = fixture
        .service()
        .with_binding_resolver(forgetful)
        .start(&fixture.scope, fixture.definition.id, None, None, None)
        .await
        .unwrap_err();
    assert!(
        matches!(
            (&checked, &started),
            (
                WorkflowActivationError::BindingResolution(BindingResolutionError::InvalidManifest),
                WorkflowStartError::BindingResolution(BindingResolutionError::InvalidManifest),
            )
        ),
        "{checked:?}, {started:?}"
    );
}

#[tokio::test]
async fn a_workflow_without_slots_does_not_ask_for_them() {
    let fixture = Fixture::new().await;
    let workspace = Workspace::failing(BindingResolutionError::Unavailable);
    fixture
        .activation()
        .with_binding_resolver(workspace.clone())
        .validate_definition(&fixture.scope, &fixture.definition)
        .await
        .unwrap();
    assert_eq!(workspace.asked.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_start_names_the_slots_that_lost_what_they_held() {
    let definition = workflow(&[node("one"), node("two")]);
    let fixture = Fixture::new_with(frozen_with_resource_bound_action(), definition).await;
    let error = fixture
        .service()
        .with_binding_resolver(Workspace::with(&[None, Some(SlotFault::NotFound)]))
        .start(&fixture.scope, fixture.definition.id, None, None, None)
        .await
        .unwrap_err();
    let WorkflowStartError::BindingResolution(BindingResolutionError::Unfilled(slots)) = &error
    else {
        panic!("the start names the slot, not {error:?}");
    };
    let places = described(&slots.activation_diagnostics());
    assert_eq!(places.len(), 1);
    assert_eq!(places[0][1], "/nodes/two/slot_bindings/client");
    assert_eq!(places[0][5], "the chosen resource does not exist");
}

/// The warnings of a test, each with its fields.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
                self.0 += &format!("{field}={value:?} ");
            }
        }
        if *event.metadata().level() == tracing::Level::WARN {
            let mut fields = Fields(String::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
    }
}

#[tokio::test]
async fn a_start_that_nobody_waits_for_leaves_the_slots_in_the_log() {
    use tracing_subscriber::layer::SubscriberExt;

    let definition = workflow(&[node("one"), node("two")]);
    let fixture = Fixture::new_with(frozen_with_resource_bound_action(), definition).await;
    let warnings = Warnings::default();
    let subscriber = tracing_subscriber::registry().with(warnings.clone());
    let guard = tracing::subscriber::set_default(subscriber);
    // While only one subscriber is alive, `tracing` asks the current thread's
    // one whether a call site is of interest. A test on another thread that
    // logs this warning first has none there, and would switch it off for all.
    let second = tracing::Dispatch::new(tracing_subscriber::registry());
    fixture
        .service()
        .with_binding_resolver(Workspace::with(&[Some(SlotFault::NotFound)]))
        .start(&fixture.scope, fixture.definition.id, None, None, None)
        .await
        .unwrap_err();
    drop((guard, second));

    let warnings = warnings.0.lock().unwrap();
    let [warning] = warnings.as_slice() else {
        panic!("one start leaves one warning: {warnings:?}");
    };
    for part in [
        "slots hold nothing they can run with",
        &fixture.definition.id.to_string(),
        "/nodes/one/slot_bindings/client",
        "place_count=1",
    ] {
        assert!(warning.contains(part), "{part} is missing in {warning}");
    }
}

#[test]
fn an_answer_without_a_slot_is_no_answer() {
    assert_eq!(UnfilledSlots::new(Vec::new()), None);
}
