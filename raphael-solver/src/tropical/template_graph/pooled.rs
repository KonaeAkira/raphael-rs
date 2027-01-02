//! The moves of Contour, without those that another move beats.
use super::{
    Craft, ReducedState, Template, Weights,
    buffs::Representative,
    explore::{Edge, Explorer, Setup},
};
use crate::AtomicFlag;
use dp_tables::{BuildError, Graph, Outcomes, memory::MemoryBudget};
use raphael_sim::Effects;

/// A table with more nodes is not built.
pub(super) const NODE_LIMIT: usize = 1 << 20;

/// A Contour action. Cost and minimum CP include the value of durability.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PooledEdge {
    pub cost: i32,
    pub progress: i32,
    pub quality: i32,
    pub can_end: bool,
    pub min_cp: i32,
}

impl Edge {
    fn pool(self, step: i32, live: i32) -> PooledEdge {
        let cost = self.cost.div_euclid(step);
        PooledEdge {
            cost,
            progress: self.cover,
            quality: self.earns,
            can_end: self.can_end,
            min_cp: cost.max(live.div_euclid(step)),
        }
    }
}

impl PooledEdge {
    fn beats(&self, other: &Self) -> bool {
        self.cost <= other.cost
            && self.progress >= other.progress
            && self.quality >= other.quality
            && self.can_end >= other.can_end
    }
}

/// The buffs do not use the bits from this one on.
const LEVEL_BITS: u32 = 48;

/// A move with one or two outcomes.
#[derive(Clone, Copy, Debug)]
struct Move {
    /// The nodes that the move leads to. They differ only in the `unreliable_level`.
    key: u64,
    /// These are equal if the move has one outcome.
    edges: [PooledEdge; 2],
}

impl Move {
    fn key(buffs: Effects, [a, b]: [u8; 2]) -> u64 {
        debug_assert!(buffs.into_bits() >> LEVEL_BITS == 0);
        buffs.into_bits() | u64::from(a) << LEVEL_BITS | u64::from(b) << (LEVEL_BITS + 8)
    }

    fn outcomes(self) -> Outcomes<(Template, PooledEdge)> {
        let buffs = Effects::from_bits(self.key & ((1 << LEVEL_BITS) - 1));
        let [a, b] = [LEVEL_BITS, LEVEL_BITS + 8].map(|bits| (self.key >> bits) as u8);
        let to = |unreliable_level| Template {
            buffs,
            unreliable_level,
        };
        if a == b {
            Outcomes::Single((to(a), self.edges[0]))
        } else {
            Outcomes::Worst([(to(a), self.edges[0]), (to(b), self.edges[1])])
        }
    }

    fn beats(&self, other: &Self) -> bool {
        self.key == other.key
            && self.edges[0].beats(&other.edges[0])
            && self.edges[1].beats(&other.edges[1])
    }
}

/// `moves` must be sorted by `Move::key` and then by cost.
fn remove_beaten(moves: &mut Vec<Move>) {
    let mut group = 0;
    let mut kept = 0;
    for i in 0..moves.len() {
        let new = moves[i];
        if moves[group].key != new.key {
            group = kept;
        }
        if moves[group..kept].iter().any(|old| old.beats(&new)) {
            continue;
        }
        // Moves with the same cost come in any order. The new one cannot beat a cheaper one.
        let cheaper =
            moves[group..kept].partition_point(|old| old.edges[0].cost < new.edges[0].cost);
        let mut next = group + cheaper;
        for old in group + cheaper..kept {
            if !new.beats(&moves[old]) {
                moves[next] = moves[old];
                next += 1;
            }
        }
        moves[next] = new;
        kept = next + 1;
    }
    moves.truncate(kept);
}

/// The graph of `reduce`, with its budgets in steps of `budget_step`, and the weights of `reduce`.
pub fn pooled_graph<V: Fn(&Craft) -> ReducedState + Sync>(
    setup: &Setup,
    reduce: V,
    budget_step: i32,
    memory: &MemoryBudget,
    stop: &AtomicFlag,
) -> Result<(Graph<Template, PooledEdge>, Weights), BuildError> {
    let mut explorer = Explorer::new(setup, reduce);
    let explored = explorer.explore(
        NODE_LIMIT,
        memory,
        stop,
        |explorer, node, representatives| explorer.moves(node, representatives, budget_step),
    );
    let mut graph = explored?;
    // Only nodes that differ in their `unreliable_level` are often equal.
    if setup.settings.adversarial {
        graph = graph.merge_equal()?;
    }
    Ok((graph, explorer.weights))
}

impl<'g, V: Fn(&Craft) -> ReducedState + Sync> Explorer<'g, V> {
    /// The moves of `node` that no other one beats, with their budgets in steps of `budget_step`.
    pub(super) fn moves(
        &self,
        node: Template,
        representatives: &[Representative],
        budget_step: i32,
    ) -> impl Iterator<Item = Outcomes<(Template, PooledEdge)>> + use<'g, V> {
        let live = self.least_live(node.buffs, representatives);
        let stays = Move::key(node.buffs, [node.unreliable_level; 2]);
        let mut moves = Vec::with_capacity(self.setup.actions.len());
        self.each_step(node, representatives, |step| {
            let edges = self.edges(step).map(|edge| edge.pool(budget_step, live));
            let key = Move::key(step.to.buffs, step.unreliable_levels);
            // A repair can cost nothing. If it also changes nothing that the reduced state shows
            // then a walk does not need it.
            let first = edges[0];
            if key != stays || first.cost < 0 || first.progress > 0 || first.quality > 0 {
                moves.push(Move { key, edges });
            }
        });
        moves.sort_unstable_by_key(|m| (m.key, m.edges[0].cost));
        remove_beaten(&mut moves);
        moves.into_iter().map(Move::outcomes)
    }

    /// The least budget of a craft that can go on: 5 durability, and 5 that the last action overdraws.
    fn least_live(&self, node: Effects, representatives: &[Representative]) -> i32 {
        let budgets = representatives
            .iter()
            .map(|representative| representative.reduced.budget);
        let least = budgets.fold(self.constant(node).budget, i32::min);
        least + 2 * self.weights.durability[0]
    }
}
