//! A graph for tables that count steps. What a step is worth can differ from table to table, so each
//! edge keeps the `ResourceChange` of every step that it stands for.
use super::{
    prices::Prices,
    state::{Requirement, ResourceChange, Terms},
};
use crate::tropical::{
    CheckedSettings, TABLE_BYTES,
    horizon::{NODE_LIMIT, RewardRule},
    template_graph::{
        self, Amounts, Craft, Explorer, MergedStep, ReducedState, Representative, Setup, Template,
        UnreliableLevels, round_up,
    },
};
use crate::{AtomicFlag, actions::FULL_SEARCH_ACTIONS};
use dp_tables::{
    BuildError, Graph, GraphBuilder, MoveStorage, Outcomes, Place, Refusal, Scratch, Shape,
    memory::{Buffer, MemoryBudget},
};
use raphael_sim::{Action, Effects, Settings};

/// The possible levels of `unreliable_quality` that the graph tells apart: none and any. The two
/// cases of a state are then that the last touch was Normal and that it was Poor.
pub(super) const UNRELIABLE_LEVELS: UnreliableLevels = UnreliableLevels::NONE_AND_ANY;
pub(super) const AFTER_NORMAL: u8 = 0;
pub(super) const AFTER_POOR: u8 = 1;

/// Steps that spend and cover the same and lead to the same nodes are one edge, which is worth as much
/// as the best of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edge {
    /// An index into `TemplateGraph::changes`.
    changes: u32,
    change_count: u32,
    pub steps: u8,
    /// Progress or quality in the units of the selected target.
    pub toward_target: u16,
    pub can_end: bool,
    /// How much less value the step gives than with the first outcome.
    less_value: i32,
}

impl Edge {
    pub(super) fn less_value(&self) -> i32 {
        self.less_value
    }

    pub(super) fn changes<'a>(&self, changes: &'a [ResourceChange]) -> &'a [ResourceChange] {
        &changes[self.changes as usize..][..self.change_count as usize]
    }
}

/// The changes of the moves of one node, each with the index of its move.
type ChangesOfMoves = Vec<(u32, ResourceChange)>;

/// The moves of `node` with their changes. `Edge::changes` counts from the first change of the node.
fn moves<V: Fn(&Craft) -> ReducedState + Sync>(
    explorer: &Explorer<'_, V>,
    terms: Terms,
    node: Template,
    representatives: &[Representative],
) -> (Vec<Outcomes<(Template, Edge)>>, ChangesOfMoves) {
    let waited = explorer.wait(node, representatives[0].buffs);
    let wait_edge = Edge {
        changes: 0,
        change_count: 0,
        steps: 1,
        toward_target: 0,
        can_end: false,
        less_value: 0,
    };
    // `best_walk` takes the first of several best moves, so it prefers to wait.
    let combos = explorer.setup.actions.len();
    let mut edges = Vec::with_capacity(combos);
    edges.push(([waited; 2], [wait_edge; 2]));
    let mut changes = Vec::with_capacity(combos);
    changes.push((0, ResourceChange::WAIT));
    explorer.each_step(node, representatives, |step: &MergedStep| {
        let seen = explorer.edges(step);
        let to = step.unreliable_levels.map(|unreliable_level| Template {
            buffs: step.to.buffs,
            unreliable_level,
        });
        let Amounts {
            cp,
            progress_left,
            quality,
            steps_left,
            ..
        } = step.changes[0];
        if to == [waited; 2] && steps_left == -1 && cp <= 0 && progress_left == 0 && quality == 0 {
            return;
        }
        let edge = |seen: template_graph::Edge, less_value| Edge {
            changes: 0,
            change_count: 0,
            steps: seen.cost as u8,
            // `TemplateGraph::new` limits the needs of a craft, so `u16::MAX` covers all of them.
            toward_target: round_up(seen.cover.max(0), terms.base)
                .try_into()
                .unwrap_or(u16::MAX),
            can_end: step.can_end,
            less_value,
        };
        let both = [
            edge(seen[0], 0),
            edge(seen[1], seen[0].earns - seen[1].earns),
        ];
        // A node has few edges, so a search is faster than a map.
        let found = edges.iter().position(|other| *other == (to, both));
        let index = found.unwrap_or_else(|| {
            edges.push((to, both));
            edges.len() - 1
        });
        changes.push((index as u32, ResourceChange::new(step, terms)));
    });
    // `BuffClasses` looks at the changes in the order of the actions.
    changes.sort_by_key(|&(edge, _)| edge);
    changes.dedup();
    let mut found = changes.chunk_by(|(a, _), (b, _)| a == b);
    let mut first = 0;
    let moves = edges.into_iter().map(|(to, both)| {
        let of_edge = found.next().expect("every edge has a change");
        let changes = first;
        first += of_edge.len() as u32;
        let [a, b] = both.map(|edge| Edge {
            changes,
            change_count: of_edge.len() as u32,
            ..edge
        });
        if to[0] == to[1] {
            Outcomes::Single((to[0], a))
        } else {
            Outcomes::Worst([(to[0], a), (to[1], b)])
        }
    });
    (moves.collect(), changes)
}

/// The graph of `terms`, and the changes that its edges refer to.
fn explore(
    setup: &Setup,
    terms: Terms,
    memory: &MemoryBudget,
    stop: &AtomicFlag,
) -> Result<(Graph<Template, Edge>, Buffer<ResourceChange>), BuildError> {
    let explorer = Explorer::new(setup, |craft| terms.reduce(craft));
    let initial = Effects::initial(&setup.settings);
    let expand = |node: Template| {
        let buffs = Terms::representative(node.buffs, initial);
        moves(&explorer, terms, node, &[explorer.representative(buffs)])
    };
    let mut changes = memory.buffer(0)?;
    let mut graph = GraphBuilder::new(explorer.root(), NODE_LIMIT, memory, stop)?;
    while let Some(batch) = graph.next_batch() {
        batch.expand_with(expand, |(row, of_node)| {
            let first = changes.len() as u32;
            for (_, change) in of_node {
                changes.push_or_grow(change)?;
            }
            let numbered = move |(to, edge): (Template, Edge)| {
                let changes = first + edge.changes;
                (to, Edge { changes, ..edge })
            };
            Ok(row.into_iter().map(move |both| both.map(numbered)))
        })?;
    }
    changes.shrink_to_fit();
    Ok((graph.finish()?, changes))
}

/// What the graph and the lookups need to know about the craft.
pub(super) struct Model {
    pub(super) settings: CheckedSettings,
    pub(super) terms: Terms,
}

impl Model {
    fn new(settings: CheckedSettings, requirement: Requirement) -> Self {
        let terms = Terms::new(&settings.simulator_settings, requirement);
        Self { settings, terms }
    }

    /// The progress that a state with `effects` and no progress needs besides the bonus of Muscle
    /// Memory.
    #[inline]
    pub(super) fn progress_needed(&self, effects: Effects) -> i32 {
        i32::from(self.settings.max_progress()) - self.terms.muscle_memory(effects)
    }
}

/// The graph of a craft, and what the tables with all prices have in common.
pub(super) struct TemplateGraph {
    pub(super) model: Model,
    pub(super) graph: Graph<Template, Edge>,
    /// See `Edge::changes`.
    pub(super) changes: Buffer<ResourceChange>,
    pub(super) exact: Shape<Template, Edge>,
    /// The shape if durability is free. Waste Not only saves durability and prevents some actions, so
    /// a state without it has every move of the state with it at the same price. Its value is an upper
    /// bound for both.
    pub(super) free_durability: Shape<Template, Edge>,
    /// The memory of these fields without the `NodeMap`.
    pub(super) bytes: usize,
}

impl TemplateGraph {
    pub(super) fn new(
        settings: CheckedSettings,
        requirement: Requirement,
        reward_in_exact_steps: RewardRule,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
    ) -> Result<Self, BuildError> {
        let sim = &settings.simulator_settings;
        let model = Model::new(settings, requirement);
        let (target, _) = model.terms.root(sim);
        let target = u16::try_from(target).map_err(|_| Refusal::TooLarge)?;
        // A wait pays for these. `Prices::perfection` counts what Trained Perfection saves.
        let paid = [
            Action::Observe,
            Action::MasterMend,
            Action::ImmaculateMend,
            Action::Manipulation,
            Action::TrainedPerfection,
        ];
        let combos = FULL_SEARCH_ACTIONS.iter().map(|combo| combo.actions());
        let setup = Setup {
            settings: Settings {
                allowed_actions: sim.allowed_actions.remove(Action::TrainedPerfection),
                ..*sim
            },
            actions: combos
                .filter(|combo| !paid.iter().any(|&action| **combo == [action]))
                .collect(),
            unreliable_levels: UNRELIABLE_LEVELS,
        };
        let (graph, changes) = explore(&setup, model.terms, memory, stop)?;
        let scratch = Scratch {
            bytes: TABLE_BYTES,
            stop,
        };
        let exact = reward_in_exact_steps(&graph, target)?
            .layout(&scratch)?
            .move_storage(MoveStorage::SharedShape)?;
        let free_durability = exact.stand_in(|node| Template {
            buffs: node.buffs.with_waste_not(0),
            ..*node
        })?;
        Ok(Self {
            bytes: graph.bytes()
                + exact.cost_and_cover_bytes()
                + exact.bytes()
                + free_durability.bytes()
                + changes.bytes(),
            model,
            graph,
            changes,
            exact,
            free_durability,
        })
    }

    pub(super) fn for_prices(&self, price: Prices) -> &Shape<Template, Edge> {
        if price.durability == 0 {
            &self.free_durability
        } else {
            &self.exact
        }
    }

    pub(super) fn root(&self) -> Template {
        let (&root, _) = self.graph.nodes().next().expect("a graph has a root");
        root
    }

    /// The number of moves if each change is a move of its own. A move with two outcomes counts twice.
    pub(super) fn change_count(&self) -> usize {
        let moves = self.graph.nodes().flat_map(|(_, moves)| moves);
        let counts = moves.map(|outcomes| match outcomes {
            Outcomes::Single((_, edge)) => edge.changes(&self.changes).len(),
            Outcomes::Worst(pair) => pair
                .map(|(_, edge)| edge.changes(&self.changes).len())
                .iter()
                .sum(),
        });
        counts.sum()
    }

    /// `None` if the graph does not have the node. This hashes the node.
    #[inline]
    pub(super) fn find(&self, effects: Effects, unreliable_level: u8) -> Option<Places> {
        // `budget` counts the turns of Manipulation.
        let craft = Craft::empty(effects.with_manipulation(0));
        let node = self.graph.find(&Template {
            buffs: self.model.terms.reduce(&craft).buffs,
            unreliable_level,
        })?;
        Some(Places {
            exact: self.exact.place(node)?,
            free_durability: self.free_durability.place(node)?,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct Places {
    pub(super) exact: Place,
    pub(super) free_durability: Place,
}

impl Places {
    #[inline]
    pub(super) fn for_prices(self, price: Prices) -> Place {
        if price.durability == 0 {
            self.free_durability
        } else {
            self.exact
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
