//! A graph for tables that count steps. What a step is worth can differ from table to table, so each
//! edge keeps the `ResourceUsage` of every step that it stands for.
use super::{
    prices::Prices,
    state::{Change, Requirement, ResourceUsage, Terms},
};
use crate::tropical::{
    CheckedSettings, TABLE_BYTES,
    horizon::{NODE_LIMIT, RewardRule},
    template_graph::{
        self, Amounts, Craft, Explorer, MergedStep, ReducedState, Representative, RepresentativeOf,
        Setup, Template, UnreliableLevels, round_up,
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
    /// An index into `TemplateGraph::usages`.
    usages: u32,
    usage_count: u32,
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

    pub(super) fn usages<'a>(&self, usages: &'a [ResourceUsage]) -> &'a [ResourceUsage] {
        &usages[self.usages as usize..][..self.usage_count as usize]
    }
}

/// The usages of the moves of one node, each with the index of its move.
type UsagesOfMoves = Vec<(u32, ResourceUsage)>;

/// The moves of `node` with their usages. `Edge::usages` counts from the first usage of the node.
fn moves<V: Fn(&Craft) -> ReducedState + Sync>(
    explorer: &Explorer<'_, V>,
    needs_step: i32,
    node: Template,
    representatives: &[Representative],
    usage: &impl Fn(Change) -> ResourceUsage,
) -> (Vec<Outcomes<(Template, Edge)>>, UsagesOfMoves) {
    let waited = explorer.wait(node, representatives[0].buffs);
    let wait_edge = Edge {
        usages: 0,
        usage_count: 0,
        steps: 1,
        toward_target: 0,
        can_end: false,
        less_value: 0,
    };
    // `best_walk` takes the first of several best moves, so it prefers to wait.
    let combos = explorer.setup.actions.len();
    let mut edges = Vec::with_capacity(combos);
    edges.push(([waited; 2], [wait_edge; 2]));
    let mut usages = Vec::with_capacity(combos);
    usages.push((0, ResourceUsage::WAIT));
    explorer.each_step(node, representatives, |step: &MergedStep| {
        let seen = explorer.edges(step);
        let to = step.unreliable_levels.map(|unreliable_level| Template {
            buffs: step.to.buffs,
            unreliable_level,
        });
        let Amounts {
            cp,
            durability,
            progress_left,
            quality,
            steps_left,
            quality_left: _,
        } = step.changes[0];
        if to == [waited; 2] && steps_left == -1 && cp <= 0 && progress_left == 0 && quality == 0 {
            return;
        }
        let edge = |seen: template_graph::Edge, less_value| Edge {
            usages: 0,
            usage_count: 0,
            steps: seen.cost as u8,
            // `TemplateGraph::new` limits the needs of a craft, so `u16::MAX` covers all of them.
            toward_target: round_up(seen.cover.max(0), needs_step)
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
        let change = Change {
            before: step.before,
            after: step.after,
            cp,
            durability,
            progress: -progress_left,
            quality,
        };
        usages.push((index as u32, usage(change)));
    });
    // `BuffClasses` looks at the usages in the order of the actions.
    usages.sort_by_key(|&(edge, _)| edge);
    usages.dedup();
    let mut found = usages.chunk_by(|(a, _), (b, _)| a == b);
    let mut first = 0;
    let moves = edges.into_iter().map(|(to, both)| {
        let of_edge = found.next().expect("every edge has a usage");
        let usages = first;
        first += of_edge.len() as u32;
        let [a, b] = both.map(|edge| Edge {
            usages,
            usage_count: of_edge.len() as u32,
            ..edge
        });
        if to[0] == to[1] {
            Outcomes::Single((to[0], a))
        } else {
            Outcomes::Worst([(to[0], a), (to[1], b)])
        }
    });
    (moves.collect(), usages)
}

/// The budget of the function must be the steps. `usage` gets every step.
#[expect(clippy::too_many_arguments)]
fn explore<V: Fn(&Craft) -> ReducedState + Sync>(
    setup: &Setup,
    needs_step: i32,
    node_limit: usize,
    memory: &MemoryBudget,
    stop: &AtomicFlag,
    reduce: V,
    representative: RepresentativeOf<'_>,
    usage: impl Fn(Change) -> ResourceUsage + Sync,
) -> Result<(Graph<Template, Edge>, Buffer<ResourceUsage>), BuildError> {
    let explorer = Explorer::new(setup, reduce);
    let expand = |node: Template| {
        let representatives = [explorer.representative(representative(node.buffs))];
        moves(&explorer, needs_step, node, &representatives, &usage)
    };
    let mut usages = memory.buffer(0)?;
    let mut graph = GraphBuilder::new(explorer.root(), node_limit, memory, stop)?;
    while let Some(batch) = graph.next_batch() {
        batch.expand_with(expand, |(row, of_node)| {
            let first = usages.len() as u32;
            for (_, usage) in of_node {
                usages.push_or_grow(usage)?;
            }
            let numbered = move |(to, edge): (Template, Edge)| {
                let usages = first + edge.usages;
                (to, Edge { usages, ..edge })
            };
            Ok(row.into_iter().map(move |both| both.map(numbered)))
        })?;
    }
    usages.shrink_to_fit();
    Ok((graph.finish()?, usages))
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
    /// See `Edge::usages`.
    pub(super) usages: Buffer<ResourceUsage>,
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
        let initial = Effects::initial(&setup.settings);
        let (graph, usages) = explore(
            &setup,
            model.terms.base,
            NODE_LIMIT,
            memory,
            stop,
            |craft| model.terms.reduce(craft),
            &|buffs| Terms::representative(buffs, initial),
            |change| ResourceUsage::new(&change, model.terms),
        )?;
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
                + usages.bytes(),
            model,
            graph,
            usages,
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

    /// The number of moves if each usage is a move of its own. A move with two outcomes counts twice.
    pub(super) fn usage_count(&self) -> usize {
        let moves = self.graph.nodes().flat_map(|(_, moves)| moves);
        let counts = moves.map(|outcomes| match outcomes {
            Outcomes::Single((_, edge)) => edge.usages(&self.usages).len(),
            Outcomes::Worst(pair) => pair
                .map(|(_, edge)| edge.usages(&self.usages).len())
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
