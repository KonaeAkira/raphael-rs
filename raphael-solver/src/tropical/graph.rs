//! The graph of effects behind both bounds. Only adversarial mode uses the second
//! outcome of a touch and the second case of a state.
use super::{CheckedSettings, best_quality};
use crate::actions::{ActionCombo, FULL_SEARCH_ACTIONS, use_action_combo};
use crate::{AtomicFlag, SolverException, SolverSettings};
use raphael_sim::{Action, Combo, Effects, Settings, SimulationState, TricksOfTheTrade};
use rustc_hash::FxHashMap;

const CP: u16 = 2000;
const DUR: u16 = 100;

/// The `unreliable_quality` of a node after Poor. It covers any loss from Poor, and is
/// kept until a touch uses it or it expires.
const ANY_LOSS: u16 = u16::MAX;

/// Effects of a node in the graph of a bound. `after_poor` means that the last touch that
/// Poor could hit was Poor, so that the next one cannot be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Node {
    pub(super) effects: Effects,
    pub(super) after_poor: bool,
}

/// What an action leads to from a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Outcome<N> {
    pub(super) child: N,
    pub(super) quality: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcomes<T> {
    Single(T),
    /// The Normal and the Poor outcome of a touch that Poor can hit. The value of the
    /// touch is the smaller of the two.
    Either([T; 2]),
}

impl<T> Outcomes<T> {
    fn map<U>(self, mut f: impl FnMut(T) -> U) -> Outcomes<U> {
        match self {
            Self::Single(outcome) => Outcomes::Single(f(outcome)),
            Self::Either(pair) => Outcomes::Either(pair.map(f)),
        }
    }
}

impl Node {
    pub(super) fn initial(sim: &Settings) -> Self {
        Self {
            effects: Effects::initial(sim),
            after_poor: false,
        }
    }

    pub(super) fn state(self, cp: u16, durability: u16) -> SimulationState {
        SimulationState {
            effects: self.effects,
            cp,
            durability,
            progress: 0,
            quality: 0,
            unreliable_quality: if self.after_poor { ANY_LOSS } else { 0 },
        }
    }

    pub(super) fn tick_down(self) -> Self {
        Self {
            effects: self.effects.tick_down().with_combo(Combo::None),
            after_poor: self.after_poor && self.effects.adversarial_guard_active(),
        }
    }

    /// The outcomes of an action that led from `Node::state` to `after`.
    pub(super) fn outcomes(after: SimulationState) -> Outcomes<Outcome<Self>> {
        let outcome = |after_poor, quality| Outcome {
            child: Self {
                effects: after.effects,
                after_poor,
            },
            quality,
        };
        match after.unreliable_quality {
            0 => Outcomes::Single(outcome(false, after.quality)),
            ANY_LOSS => Outcomes::Single(outcome(true, after.quality)),
            loss => Outcomes::Either([
                outcome(false, after.quality + loss),
                outcome(true, after.quality),
            ]),
        }
    }
}

/// The moves out of one node, or one value for each of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Moves<E> {
    pub(super) single: Vec<E>,
    /// See `Outcomes::Either`.
    pub(super) either: Vec<[E; 2]>,
}

impl<E> Moves<E> {
    pub(super) fn new() -> Self {
        Self {
            single: Vec::new(),
            either: Vec::new(),
        }
    }

    pub(super) fn push(&mut self, outcomes: Outcomes<E>) {
        match outcomes {
            Outcomes::Single(e) => self.single.push(e),
            Outcomes::Either(pair) => self.either.push(pair),
        }
    }

    /// Every move, including both outcomes of each pair.
    pub(super) fn iter(&self) -> impl Iterator<Item = &E> {
        self.single.iter().chain(self.either.iter().flatten())
    }

    pub(super) fn map<U>(&self, mut f: impl FnMut(&E) -> U) -> Moves<U> {
        Moves {
            single: self.single.iter().map(&mut f).collect(),
            either: self
                .either
                .iter()
                .map(|pair| pair.each_ref().map(&mut f))
                .collect(),
        }
    }
}

/// The quality of a state if the last touch that Poor could hit was Normal, or if it was
/// Poor. The value of a state is the smaller of its cases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WorstCase {
    after_poor: bool,
    earned: u32,
}

impl WorstCase {
    /// The Normal case, and the Poor case if Poor would cost quality.
    #[inline]
    pub(super) fn split(state: SimulationState) -> (Self, Option<Self>) {
        let normal = Self {
            after_poor: false,
            earned: best_quality(state),
        };
        let poor = (state.unreliable_quality != 0).then_some(Self {
            after_poor: true,
            earned: u32::from(state.quality),
        });
        (normal, poor)
    }

    #[inline]
    pub(super) fn node(self, effects: Effects) -> Node {
        Node {
            effects,
            after_poor: self.after_poor,
        }
    }

    #[inline]
    pub(super) fn earned(self) -> u32 {
        self.earned
    }
}

/// The index of a node in `Nodes::by_id`.
#[derive(Clone, Copy, Debug, Default, PartialOrd, Ord, PartialEq, Eq)]
#[repr(transparent)]
pub(super) struct NodeId(pub(super) usize);

struct NodeIndex {
    /// One map for each value of `after_poor`.
    by_effects: [FxHashMap<Effects, NodeId>; 2],
    by_id: Vec<Node>,
}

impl NodeIndex {
    fn new() -> Self {
        Self {
            by_effects: Default::default(),
            by_id: Vec::new(),
        }
    }

    #[inline]
    fn get(&self, node: Node) -> Option<NodeId> {
        self.by_effects[usize::from(node.after_poor)]
            .get(&node.effects)
            .copied()
    }

    fn get_or_insert(&mut self, node: Node) -> NodeId {
        let by_effects = &mut self.by_effects[usize::from(node.after_poor)];
        *by_effects.entry(node.effects).or_insert_with(|| {
            let id = NodeId(self.by_id.len());
            self.by_id.push(node);
            id
        })
    }
}

/// What an action costs and the progress it adds. `progress` includes the credit for
/// Muscle Memory, and `synthesis` tells whether there is any without that credit.
#[derive(Clone, Copy)]
pub(super) struct Step {
    pub(super) action: ActionCombo,
    pub(super) cp: i32,
    pub(super) dur: i32,
    pub(super) progress: i32,
    pub(super) synthesis: bool,
}

/// The differences between the graphs of the two bounds.
pub(super) trait Relaxation: Copy {
    type Edge;

    /// Merge effects that the bound does not distinguish.
    fn key(self, effects: Effects) -> Effects;

    fn edge(self, step: Step, outcome: Outcome<NodeId>) -> Self::Edge;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GraphError {
    Interrupted,
    /// More nodes than the limit.
    TooLarge,
}

/// Why a search has no bound of some kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BoundError {
    Interrupted,
    /// The settings do not support the bound, its table is too large or does not fit its
    /// types, or it excludes every length that Horizon tries. A search can continue without it.
    Unavailable,
}

impl BoundError {
    /// Replace an unavailable bound with `None`.
    pub(super) fn optional<T>(result: Result<T, Self>) -> Result<Option<T>, SolverException> {
        match result {
            Ok(bound) => Ok(Some(bound)),
            Err(Self::Unavailable) => Ok(None),
            Err(Self::Interrupted) => Err(SolverException::Interrupted),
        }
    }
}

impl From<GraphError> for BoundError {
    fn from(error: GraphError) -> Self {
        match error {
            GraphError::Interrupted => Self::Interrupted,
            GraphError::TooLarge => Self::Unavailable,
        }
    }
}

pub(super) struct Nodes<R> {
    pub(super) relaxation: R,
    pub(super) settings: CheckedSettings,
    index: NodeIndex,
    /// The most progress that Muscle Memory can add.
    mm: u16,
}

pub(super) struct Graph<R: Relaxation> {
    pub(super) nodes: Nodes<R>,
    pub(super) edges: Vec<Moves<R::Edge>>,
    /// The child of each node when one step passes without an action.
    pub(super) tick: Vec<NodeId>,
}

impl<R: Relaxation> Graph<R> {
    pub(super) fn build(
        relaxation: R,
        settings: CheckedSettings,
        node_limit: usize,
        stop: &AtomicFlag,
    ) -> Result<Self, GraphError> {
        let mut sim = *settings;
        let mm = crate::utils::maximum_muscle_memory_utilization(&sim.simulator_settings) + 1;
        let start = Node::initial(&sim.simulator_settings);
        // The simulator limits CP to `max_cp`, so leave room for the CP that Tricks restores.
        sim.simulator_settings.max_cp = CP + TricksOfTheTrade::CP_RESTORE;
        sim.simulator_settings.max_durability = DUR;
        sim.simulator_settings.max_progress = u16::MAX;
        let mut graph = Self {
            nodes: Nodes {
                relaxation,
                settings,
                index: NodeIndex::new(),
                mm,
            },
            edges: Vec::new(),
            tick: Vec::new(),
        };
        graph.nodes.insert(start);
        while let Some(&node) = graph.nodes.by_id().get(graph.edges.len()) {
            if stop.is_set() {
                return Err(GraphError::Interrupted);
            }
            if graph.nodes.by_id().len() > node_limit {
                return Err(GraphError::TooLarge);
            }
            let row = graph.row(&sim, node);
            graph.edges.push(row);
        }
        Ok(graph)
    }

    /// Add the child of `node` when no action is used, and return the moves of every action.
    fn row(&mut self, sim: &SolverSettings, node: Node) -> Moves<R::Edge> {
        let tick = self.nodes.insert(node.tick_down());
        self.tick.push(tick);
        let mut row = Moves::new();
        for action in FULL_SEARCH_ACTIONS {
            // Trained Eye reads accumulated quality. Its opener guard can
            // survive only Heart and Soul and Quick Innovation, both worth zero.
            let Ok(after) = use_action_combo(sim, node.state(CP, DUR), action) else {
                continue;
            };
            let step = Step {
                action,
                cp: i32::from(CP) - i32::from(after.cp),
                dur: i32::from((DUR - after.durability) / 5),
                progress: i32::from(after.progress)
                    + i32::from(self.nodes.muscle_memory(after.effects)),
                synthesis: after.progress > 0,
            };
            let outcomes = Node::outcomes(after).map(|outcome| Outcome {
                child: self.nodes.insert(outcome.child),
                quality: outcome.quality,
            });
            // A step without an action leads to the same node for free. Each bound pays for
            // repairs and Trained Perfection separately.
            if action.steps() == 1
                && step.cp >= 0
                && step.progress == 0
                && outcomes
                    == Outcomes::Single(Outcome {
                        child: tick,
                        quality: 0,
                    })
            {
                continue;
            }
            let mut push = |step| {
                row.push(outcomes.map(|outcome| self.nodes.relaxation.edge(step, outcome)));
            };
            push(step);
            // A final action may consume five durability beyond the
            // remaining budget. Underfunded Groundwork loses half its gain.
            if action == ActionCombo::Single(Action::Groundwork) && node.effects.waste_not() == 0 {
                let short = Step {
                    dur: 2,
                    // A saturated gain completes every craft, but its half may be too low.
                    progress: if after.progress == u16::MAX {
                        step.progress
                    } else {
                        step.progress / 2
                    },
                    ..step
                };
                push(short);
            }
        }
        row
    }
}

impl<R: Relaxation> Nodes<R> {
    fn insert(&mut self, node: Node) -> NodeId {
        self.index.get_or_insert(self.key(node))
    }

    #[inline]
    pub(super) fn find(&self, node: Node) -> Option<NodeId> {
        self.index.get(self.key(node))
    }

    /// Clear or merge the effects that neither bound distinguishes. Both bounds pay for repairs
    /// and Trained Perfection separately, `Nodes::muscle_memory` counts Muscle Memory, and more
    /// turns of Great Strides are never worse.
    #[inline]
    fn key(&self, node: Node) -> Node {
        let mut effects = node.effects;
        effects.set_manipulation(0);
        effects.set_trained_perfection_active(false);
        effects.set_trained_perfection_available(false);
        effects.set_muscle_memory(0);
        if effects.great_strides() > 0 {
            effects.set_great_strides(3);
        }
        Node {
            effects: self.relaxation.key(effects),
            ..node
        }
    }

    /// Add a copy of each node with `change` applied to its effects. The copies have the order of
    /// the nodes, and `change` must not lead to a node that is already in the graph.
    pub(super) fn add_copies(&mut self, change: impl Fn(Effects) -> Effects) {
        let count = self.index.by_id.len();
        for id in 0..count {
            let Node {
                effects,
                after_poor,
            } = self.index.by_id[id];
            let copy = self.index.get_or_insert(Node {
                effects: change(effects),
                after_poor,
            });
            debug_assert_eq!(copy, NodeId(count + id));
        }
    }

    pub(super) fn by_id(&self) -> &[Node] {
        &self.index.by_id
    }

    /// Credit for the progress that an active Muscle Memory can still add.
    #[inline]
    pub(super) fn muscle_memory(&self, effects: Effects) -> u16 {
        if effects.muscle_memory() > 0 {
            self.mm
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nodes_are_numbered_by_first_discovery() {
        let settings = crate::tropical::tests::settings(&[]);
        let root = Node::initial(&settings.simulator_settings);
        let mut other = root;
        other.effects.set_great_strides(3);
        let mut nodes = NodeIndex::new();
        let ids = [root, other, root, other].map(|node| nodes.get_or_insert(node));
        assert_eq!(ids, [0, 1, 0, 1].map(NodeId));
        assert_eq!(nodes.by_id, [root, other]);
    }
}
