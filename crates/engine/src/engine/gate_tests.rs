//! Which nodes run behind a gate.

use std::collections::BTreeSet;

use nebula_action::ActionOutput;
use nebula_execution::NodeCheckpoint;
use serde_json::json;

use super::*;
use crate::engine::resume::{StartPoints, start_points};

/// What a node of a case does.
#[derive(Clone, Copy)]
enum Does {
    Takes(&'static str),
    Fails,
}

/// Plays a graph until nothing is left to run, and returns the nodes that ran.
///
/// `edges` are `from.port -> to`. A node that `does` does not name takes `out`.
/// After every node a turn that starts anew must see the same nodes to run.
fn play(edges: &[&str], gates: &[&str], does: &[(&str, Does)]) -> BTreeSet<String> {
    let key = |name: &str| name.parse::<NodeKey>().unwrap();
    let connections: Vec<_> = edges
        .iter()
        .map(|edge| {
            let (from, to) = edge.split_once(" -> ").unwrap();
            let (from, port) = from.split_once('.').unwrap_or((from, "out"));
            Connection::new(key(from), key(to)).with_from_port(PortKey::new(port).unwrap())
        })
        .collect();
    let names: BTreeSet<_> = connections
        .iter()
        .flat_map(|edge| [edge.from_node.clone(), edge.to_node.clone()])
        .collect();
    let nodes: Vec<_> = names
        .iter()
        .map(|name| NodeDefinition::new(name.clone(), "Node", "test", "test.node").unwrap())
        .collect();
    let graph = DependencyGraph::from_parts(&nodes, &connections)
        .unwrap()
        .with_gates(gates.iter().map(|name| key(name)));
    let ids: Vec<_> = names.into_iter().collect();
    let required: HashMap<_, _> = ids
        .iter()
        .map(|id| (id.clone(), graph.incoming_connections(id.clone()).len()))
        .collect();

    let mut state = ExecutionState::new(ExecutionId::new(), WorkflowId::new(), &ids);
    state.checkpoint = Some(nebula_execution::ExecutionCheckpoint::empty_v1());
    let mut activated = ActivatedEdges::new();
    let mut resolved = HashMap::new();
    let mut ready: VecDeque<_> = graph.entry_nodes().into();
    let mut ran = BTreeSet::new();
    while let Some(node) = ready.pop_front() {
        assert!(ran.insert(node.to_string()), "{node} runs twice");
        let result = match does.iter().find(|(name, _)| *name == node.as_str()) {
            Some((_, Does::Fails)) => None,
            Some((_, Does::Takes(port))) => Some(ActionResult::Route {
                port: PortKey::new(*port).unwrap(),
                data: ActionOutput::Value(json!(null)),
            }),
            None => Some(ActionResult::success(json!(null))),
        };
        let evidence = match &result {
            Some(result) => checkpoint::action_checkpoint(result).unwrap(),
            None => NodeCheckpoint::Failed {
                error_port_output: Some(json!(null)),
            },
        };
        let ended = if result.is_some() {
            NodeState::Completed
        } else {
            NodeState::Failed
        };
        state.override_node_state(node.clone(), ended).unwrap();
        state
            .checkpoint
            .as_mut()
            .unwrap()
            .insert(node.clone(), evidence);
        process_outgoing_edges(
            node,
            result.as_ref(),
            result.is_none().then_some("it failed"),
            &graph,
            &mut activated,
            &mut resolved,
            &required,
            &mut ready,
            &mut state,
        );

        let mut restarted = state.clone();
        for (id, node) in &state.node_states {
            // A turn that is lost may not have saved what it skipped.
            if node.state == NodeState::Skipped {
                restarted
                    .override_node_state(id.clone(), NodeState::Pending)
                    .unwrap();
            }
        }
        let StartPoints { nodes, .. } = start_points(&graph, &mut restarted).unwrap();
        assert_eq!(
            nodes.iter().collect::<BTreeSet<_>>(),
            ready.iter().collect(),
            "{edges:?} after {ran:?}"
        );
        for (id, node) in &state.node_states {
            assert_eq!(
                restarted.node_states[id].state == NodeState::Skipped,
                node.state == NodeState::Skipped,
                "{edges:?}: {id} after {ran:?}"
            );
        }
    }
    ran
}

fn names<const N: usize>(names: [&str; N]) -> BTreeSet<String> {
    names.map(str::to_owned).into()
}

/// `pay` reads the invoice of `load`, so it has an edge from there as well.
const PAYMENT: &[&str] = &[
    "load -> ask",
    "load -> pay",
    "ask.yes -> pay",
    "ask.no -> tell",
];

#[test]
fn a_declined_payment_is_not_made() {
    let takes = |port| play(PAYMENT, &["ask"], &[("ask", Does::Takes(port))]);
    assert_eq!(takes("yes"), names(["load", "ask", "pay"]));
    assert_eq!(takes("no"), names(["load", "ask", "tell"]));
    assert_eq!(takes("no_answer"), names(["load", "ask"]));
}

/// A question that could not be asked is not an approval either.
#[test]
fn a_gate_that_fails_lets_nothing_through() {
    let edges = [PAYMENT, &["ask.error -> alarm"]].concat();
    let ran = play(&edges, &["ask"], &[("ask", Does::Fails)]);
    assert_eq!(ran, names(["load", "ask", "alarm"]));
}

/// Without a gate any edge is a way in, as it always was.
#[test]
fn other_nodes_with_ports_are_no_condition() {
    let ran = play(PAYMENT, &[], &[("ask", Does::Takes("no"))]);
    assert_eq!(ran, names(["load", "ask", "pay", "tell"]));
}

#[test]
fn a_node_further_behind_the_gate_waits_for_the_answer_too() {
    let edges = [
        "load -> ask",
        "ask.yes -> reserve",
        "reserve -> pay",
        "load -> pay",
        "pay -> log",
        "load -> log",
    ];
    let takes = |port| play(&edges, &["ask"], &[("ask", Does::Takes(port))]);
    assert_eq!(
        takes("yes"),
        names(["load", "ask", "reserve", "pay", "log"])
    );
    assert_eq!(takes("no"), names(["load", "ask"]));
}

#[test]
fn small_sums_go_past_the_question() {
    let edges = [
        "load -> size",
        "size.large -> ask",
        "size.small -> pay",
        "ask.yes -> pay",
        "load -> pay",
    ];
    let run = |size, answer| {
        play(
            &edges,
            &["ask"],
            &[("size", Does::Takes(size)), ("ask", Does::Takes(answer))],
        )
    };
    assert_eq!(run("small", "no"), names(["load", "size", "pay"]));
    assert_eq!(run("large", "yes"), names(["load", "size", "ask", "pay"]));
    assert_eq!(run("large", "no"), names(["load", "size", "ask"]));
}

#[test]
fn two_questions_side_by_side_need_two_approvals() {
    let edges = [
        "load -> ann",
        "load -> bob",
        "ann.yes -> pay",
        "bob.yes -> pay",
    ];
    for (ann, bob, is_paid) in [
        ("yes", "yes", true),
        ("yes", "no", false),
        ("no", "yes", false),
        ("no", "no", false),
    ] {
        let ran = play(
            &edges,
            &["ann", "bob"],
            &[("ann", Does::Takes(ann)), ("bob", Does::Takes(bob))],
        );
        assert_eq!(ran.contains("pay"), is_paid, "ann: {ann}, bob: {bob}");
    }
}

#[test]
fn somebody_else_may_answer_after_nobody_did() {
    let edges = [
        "load -> ann",
        "ann.yes -> pay",
        "ann.no_answer -> boss",
        "boss.yes -> pay",
        "load -> pay",
    ];
    for (ann, boss, is_paid) in [
        ("yes", "no", true),
        ("no_answer", "yes", true),
        ("no_answer", "no", false),
        ("no", "yes", false),
    ] {
        let ran = play(
            &edges,
            &["ann", "boss"],
            &[("ann", Does::Takes(ann)), ("boss", Does::Takes(boss))],
        );
        assert_eq!(ran.contains("pay"), is_paid, "ann: {ann}, boss: {boss}");
    }
}

/// Every answer may lead to one node.
#[test]
fn a_node_that_every_answer_leads_to_runs_after_each() {
    let edges = [
        "ask.yes -> pay",
        "pay -> report",
        "ask.no -> report",
        "load -> report",
        "load -> ask",
    ];
    for answer in ["yes", "no"] {
        let ran = play(&edges, &["ask"], &[("ask", Does::Takes(answer))]);
        assert!(ran.contains("report"), "{answer}: {ran:?}");
    }
}

/// What counts is an input that arrived from behind the question, and not that
/// connections lead there. Otherwise a node that only the refused answer leads
/// on to could not be told from this one.
#[test]
fn a_step_that_does_not_go_on_leaves_the_node_behind_it_out() {
    let edges = [
        "ask.yes -> check",
        "check.fine -> report",
        "ask.no -> report",
        "load -> report",
        "load -> ask",
    ];
    let does = [("ask", Does::Takes("yes")), ("check", Does::Takes("odd"))];

    let ran = play(&edges, &["ask"], &does);

    assert!(ran.contains("check"), "{ran:?}");
    assert!(!ran.contains("report"), "{ran:?}");
}
