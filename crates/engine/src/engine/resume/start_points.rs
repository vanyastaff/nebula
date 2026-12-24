//! Where a stored execution goes on.
use super::*;

/// The nodes of a stored execution that can run at once, and what is decided
/// about the edges to the others.
#[derive(Default)]
pub(super) struct StartPoints {
    pub(super) nodes: Vec<NodeKey>,
    pub(super) activated_edges: ActivatedEdges,
    pub(super) resolved_edges: HashMap<NodeKey, usize>,
}

/// Nodes whose worker is gone have not started, as far as this turn goes.
pub(super) fn restart_interrupted(state: &mut ExecutionState) {
    let interrupted: Vec<NodeKey> = state
        .node_states
        .iter()
        .filter(|(_, node)| {
            !node.state.is_terminal()
                && !matches!(node.state, NodeState::WaitingRetry | NodeState::Waiting)
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in interrupted {
        let _ = state.override_node_state(id, NodeState::Pending);
    }
}

/// Follow the edges of the finished nodes. A node that none of them leads to
/// any more is skipped in `state`.
pub(super) fn start_points(
    graph: &DependencyGraph,
    state: &mut ExecutionState,
) -> Result<StartPoints, EngineError> {
    let mut points = StartPoints::default();
    let StartPoints {
        nodes,
        activated_edges,
        resolved_edges,
    } = &mut points;
    for (node_id, node_state) in &state.node_states {
        if !node_state.state.is_terminal() {
            continue;
        }
        let evidence = state
            .checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint.nodes().get(node_id));
        let routing = match node_state.state {
            NodeState::Skipped
                if matches!(
                    evidence,
                    Some(nebula_execution::NodeCheckpoint::Bypassed {})
                ) =>
            {
                checkpoint::CheckpointRouting::Bypass
            },
            NodeState::Skipped | NodeState::Cancelled => checkpoint::CheckpointRouting::None,
            _ => checkpoint::checkpoint_routing(
                evidence.ok_or(EngineError::InvalidRecordedCheckpoint)?,
            )?,
        };
        for connection in graph.outgoing_connections(node_id.clone()) {
            let target = connection.to_node.clone();
            *resolved_edges.entry(target.clone()).or_insert(0) += 1;
            let activates_target = match &routing {
                checkpoint::CheckpointRouting::Action(result) => {
                    evaluate_edge(connection.effective_from_port(), Some(result), false)
                },
                checkpoint::CheckpointRouting::Main | checkpoint::CheckpointRouting::Bypass => {
                    evaluate_edge(connection.effective_from_port(), None, false)
                },
                checkpoint::CheckpointRouting::Error => {
                    evaluate_edge(connection.effective_from_port(), None, true)
                },
                checkpoint::CheckpointRouting::None => false,
            };
            if activates_target {
                activated_edges
                    .entry(target)
                    .or_default()
                    .insert((node_id.clone(), connection.effective_from_port().clone()));
            }
        }
    }

    let required_edges: HashMap<_, _> = state
        .node_states
        .keys()
        .map(|id| (id.clone(), graph.incoming_connections(id.clone()).len()))
        .collect();
    let unreachable: Vec<_> = state
        .node_states
        .iter()
        .filter(|(id, node)| {
            node.state == NodeState::Pending
                && required_edges.get(*id).is_some_and(|required| {
                    *required > 0 && resolved_edges.get(*id).copied().unwrap_or(0) == *required
                })
                && activated_edges.get(*id).is_none_or(HashSet::is_empty)
        })
        .map(|(id, _)| id.clone())
        .collect();
    let mut newly_ready = VecDeque::new();
    for id in unreachable {
        propagate_skip(
            id,
            graph,
            state,
            resolved_edges,
            activated_edges,
            &required_edges,
            &mut newly_ready,
        );
    }
    for (id, node) in &state.node_states {
        if node.state.is_terminal()
            || matches!(node.state, NodeState::WaitingRetry | NodeState::Waiting)
        {
            continue;
        }
        let required = required_edges.get(id).copied().unwrap_or(0);
        let resolved = resolved_edges.get(id).copied().unwrap_or(0);
        if required == 0
            || (resolved == required
                && activated_edges
                    .get(id)
                    .is_some_and(|sources| !sources.is_empty()))
        {
            nodes.push(id.clone());
        }
    }
    Ok(points)
}

/// Whether a turn that starts at `nodes` only waits for something that is not
/// due at `now`.
pub(super) fn only_waits(state: &ExecutionState, nodes: &[NodeKey], now: DateTime<Utc>) -> bool {
    nodes.is_empty() && !state.all_nodes_terminal() && !timers(state).any(|wake| wake <= now)
}

fn timers(state: &ExecutionState) -> impl Iterator<Item = DateTime<Utc>> + '_ {
    state
        .node_states
        .values()
        .filter(|node| matches!(node.state, NodeState::Waiting | NodeState::WaitingRetry))
        .filter_map(|node| node.next_attempt_at)
}

/// What a worker that recovers a stored execution has to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NextTurn {
    /// Something can run now.
    Due,
    /// Nothing before this instant, or before a signal if there is none.
    Waits(Option<DateTime<Utc>>),
}

/// Say in advance whether a recovery of `state` finds something to do.
pub(crate) fn next_turn(
    graph: &DependencyGraph,
    mut state: ExecutionState,
    now: DateTime<Utc>,
) -> Result<NextTurn, EngineError> {
    if state.node_states.is_empty() {
        return Ok(NextTurn::Due);
    }
    restart_interrupted(&mut state);
    let points = start_points(graph, &mut state)?;
    Ok(if only_waits(&state, &points.nodes, now) {
        NextTurn::Waits(timers(&state).min())
    } else {
        NextTurn::Due
    })
}
