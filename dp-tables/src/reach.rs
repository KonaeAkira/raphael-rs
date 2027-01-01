//! Whether a position may have a complete walk, without a table.
use crate::{
    BuildError, Cost, Cover, Graph, NoWalk, Node, Outcomes, Position, Refusal, Scratch,
    graph::{EdgeId, NodeId, Parts},
    most_cover::{self, Merged},
    stages::read_edges,
};
use std::num::TryFromIntError;

/// The answer of `Graph::may_have_walk`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MayHaveWalk {
    /// This proves nothing.
    Yes,
    No(NoWalk),
}

impl<N: Node, E> Graph<N, E> {
    /// Whether `from` may have a complete walk.
    ///
    /// This does not need a table. Unlike a recurrence, it allows cycles that cost nothing, but not cycles
    /// that give budget back. It takes both outcomes of a move for moves of their own and lets a walk
    /// end with every move, and it does not look for a walk if the demand is 0. So it can miss that a
    /// position has no complete walk.
    ///
    /// # Panics
    ///
    /// Panics if the graph does not have the node.
    pub fn may_have_walk(
        &self,
        from: Position<N>,
        scratch: &Scratch<'_>,
        read: impl Fn(&N, &E, &N) -> (Cost, Cover),
    ) -> Result<MayHaveWalk, BuildError> {
        let start = self.find(&from.node).expect("the graph has the node");
        let NodeId(start) = self.parts.node_map.id(start);
        let start = start as usize;
        let Parts { memory, moves, .. } = &*self.parts;
        let edges = read_edges(self, read)?;
        let counted = memory.reserve(moves.len() * size_of::<Option<i64>>())?;
        let spent = least_spent(self, &edges, start).ok_or(Refusal::CheapCycle)?;
        if from.budget < 0 {
            return Ok(MayHaveWalk::No(NoWalk(())));
        }
        // `Merged` does not allow a move that gives budget back. Shift the budget of each node by what
        // a walk to it spends at least. No move gives back more than the difference of two shifts. The
        // shift of `start` is the most that a walk from there gets back, so no shift is negative.
        let refund = -spent
            .iter()
            .flatten()
            .min()
            .expect("a walk reaches `start`");
        let shift = |NodeId(node): NodeId| spent[node as usize].map(|spent| spent + refund);
        let highest = i64::from(from.budget) + refund;
        let shifted = |node, (to, EdgeId(edge)): (NodeId, EdgeId)| {
            let (cost, cover) = edges[edge as usize];
            let [before, after] = [shift(node)?, shift(to)?];
            let needs = i64::from(cost.needs) + before;
            // No walk has the budget for a move that is left out here.
            (needs <= highest).then(|| {
                Ok(most_cover::Move {
                    child: most_cover::RowId(to.0 as usize),
                    cover: cover.demand.clamp(0, u16::MAX.into()) as u16,
                    cost: u16::try_from(i64::from(cost.spends) + before - after)?,
                    needs: u16::try_from(needs)?,
                })
            })
        };
        // A list of moves can have twice the memory that it needs, or room for the first 4 moves.
        let lists = (edges.len() + 2 * moves.len()) * 2 * size_of::<most_cover::Move>();
        let lists = memory.reserve(lists + moves.len() * size_of::<Vec<most_cover::Move>>())?;
        let _merged = memory.reserve(Merged::most_bytes(moves.len(), edges.len()))?;
        let moves = (0..).map(NodeId).zip(moves.iter()).map(|(node, moves)| {
            let outcomes = moves.iter().flat_map(Outcomes::as_slice);
            outcomes
                .filter_map(|&outcome| shifted(node, outcome))
                .collect()
        });
        let moves: Result<Vec<Vec<_>>, TryFromIntError> = moves.collect();
        let moves = moves.map_err(|_| Refusal::TooLarge)?;
        // `Merged` answers for the first row.
        let mut order = memory.collect(0..moves.len())?;
        order.swap(0, start);
        let rows = order.iter().map(|&node| (most_cover::RowId(node), node));
        let merged = Merged::new(rows, |most_cover::RowId(node)| moves[node].iter().copied());
        // The tables of `reaches` are the peak of this function.
        drop((edges, spent, counted, moves, lists));
        let demand = from.demand.max(0) as usize;
        let highest = usize::try_from(highest).map_err(|_| Refusal::TooLarge)?;
        let reaches = scratch.run(memory, |memory| {
            merged.reaches(demand, highest, memory, scratch.stop)
        })?;
        Ok(if reaches {
            MayHaveWalk::Yes
        } else {
            MayHaveWalk::No(NoWalk(()))
        })
    }
}

/// The least that a walk from `start` to each node spends, or `None` if a cycle gives budget back. A
/// node that no walk reaches has no number. This also counts walks that the budget does not allow.
fn least_spent<N, E>(
    graph: &Graph<N, E>,
    edges: &[(Cost, Cover)],
    start: usize,
) -> Option<Vec<Option<i64>>> {
    let mut spent = vec![None; graph.parts.moves.len()];
    spent[start] = Some(0);
    // Without such a cycle, the cheapest walk to a node visits no node twice.
    for _ in 0..spent.len() {
        let mut changed = false;
        for (from, moves) in graph.parts.moves.iter().enumerate() {
            let Some(before) = spent[from] else {
                continue;
            };
            for &outcomes in moves {
                outcomes.map(|(NodeId(to), EdgeId(edge))| {
                    let after = before + i64::from(edges[edge as usize].0.spends);
                    let least = &mut spent[to as usize];
                    if least.is_none_or(|least| after < least) {
                        *least = Some(after);
                        changed = true;
                    }
                });
            }
        }
        if !changed {
            return Some(spent);
        }
    }
    None
}
