//! The moves as the fill reads them, and which of them a plan keeps.
use crate::{
    Complete, Cost, Cover, Encoding, End, Graph, Node,
    fill::MoveList,
    graph::{EdgeId, NODES_PER_TASK, NodeId, Outcomes, Parts},
    memory::{Buffer, OutOfMemory},
    rows::{Place, Rows},
    schedule::NodeLayers,
};
use rayon::prelude::*;
use std::sync::Arc;

/// A move as the fill reads it. Every row reads its moves again in each layer, so this has nothing
/// that the fill does not use.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(crate) struct Packed<W> {
    pub child: Child,
    /// At least 1, so a layer reads only earlier layers.
    pub cost: u16,
    pub needs: u16,
    pub cover: u16,
    pub weight: W,
}

// The fill reads every move of a row in each layer.
const _: () = assert!(size_of::<Packed<u16>>() == 12);

/// The row that a move reads, and whether a walk can end with the move. Both are in one number
/// because a `bool` would make `Packed<u16>` 16 bytes.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(crate) struct Child(u32);

impl Child {
    pub fn new(row: u32, ends: bool) -> Self {
        assert!(row <= u32::MAX >> 1);
        Self(row << 1 | u32::from(ends))
    }

    pub fn row(self) -> u32 {
        self.0 >> 1
    }

    pub fn ends(self) -> bool {
        self.0 & 1 == 1
    }
}

impl<W> Packed<W> {
    pub fn with_weight<X>(&self, weight: X) -> Packed<X> {
        Packed {
            child: self.child,
            cost: self.cost,
            needs: self.needs,
            cover: self.cover,
            weight,
        }
    }
}

impl<W: Copy> Packed<W> {
    /// Whether this move is worth at least as much as `other` in every cell.
    pub fn beats<C: Encoding<Weight = W>>(
        &self,
        other: &Self,
        complete: Complete,
        cells: C,
    ) -> bool {
        let is_as_cheap = if complete.more_budget_helps() {
            self.cost <= other.cost
        } else {
            self.cost == other.cost
        };
        self.child.row() == other.child.row()
            && is_as_cheap
            && self.needs <= other.needs
            && self.cover >= other.cover
            && (self.child.ends() || !other.child.ends())
            && cells.is_at_least(self.weight, other.weight)
    }
}

/// What the fill reads about a move, and its edge.
pub(crate) type Move<W> = Outcomes<(Packed<W>, EdgeId)>;

impl<W: Copy> Move<W> {
    /// `Packed::beats` for moves with one or two outcomes. The value of a pair is the worse one of
    /// its outcomes. So a pair must beat `other` with both outcomes, and it is enough to beat one
    /// outcome of `other`.
    pub(crate) fn beats<C: Encoding<Weight = W>>(
        &self,
        other: &Self,
        complete: Complete,
        cells: C,
    ) -> bool {
        self.as_slice().iter().all(|(a, _)| {
            let mut others = other.as_slice().iter();
            others.any(|(b, _)| a.beats(b, complete, cells))
        })
    }
}

/// The moves that no other one beats. The first one of equal moves stays.
pub(crate) fn without_beaten<C: Encoding>(
    moves: &[Move<C::Weight>],
    complete: Complete,
    cells: C,
) -> Vec<Move<C::Weight>> {
    // The row that each move leads to first, and the index of the move.
    let mut by_child: Vec<_> = (moves.iter().zip(0..))
        .map(|(m, i): (_, usize)| (m.as_slice()[0].0.child.row(), i))
        .collect();
    by_child.sort_unstable();
    // Only a move that leads to a child of `moves[i]` can beat it.
    let is_beaten = |i: usize| {
        let children = moves[i].as_slice().iter();
        let mut others = children.flat_map(|(packed, _)| {
            let row = packed.child.row();
            let start = by_child.partition_point(|&(child, _)| child < row);
            let others = by_child[start..].iter();
            (others.take_while(move |&&(child, _)| child == row)).map(|&(_, j)| j)
        });
        others.any(|j| {
            j != i
                && moves[j].beats(&moves[i], complete, cells)
                && (j < i || !moves[i].beats(&moves[j], complete, cells))
        })
    };
    let mut kept = Vec::with_capacity(moves.len());
    kept.extend(
        (0..moves.len())
            .filter(|&i| !is_beaten(i))
            .map(|i| moves[i]),
    );
    kept
}

/// The moves of a node that the last one of `layers` has the budget for.
pub(crate) fn possible_moves<'a, N, E>(
    graph: &'a Graph<N, E>,
    limits: &'a [(Cost, Cover)],
    node: NodeId,
    NodeLayers { shift, last }: NodeLayers,
) -> impl Iterator<Item = &'a Outcomes<(NodeId, EdgeId)>> + Clone {
    let most = i32::from(last - shift);
    graph.parts.moves.of(node).iter().filter(move |outcomes| {
        let mut edges = outcomes.as_slice().iter().map(|&(_, EdgeId(edge))| edge);
        edges.all(|edge| limits[edge as usize].0.needs <= most)
    })
}

/// The inputs for packing moves, available before we know which cells the table needs.
pub(crate) struct Packing<N, E> {
    pub graph: Graph<N, E>,
    /// Every plan and table of a shape uses the same rows.
    pub rows: Arc<Rows<N>>,
    /// Each edge's cost and cover. Stand-ins share the original limits.
    pub limits: Arc<Buffer<(Cost, Cover)>>,
    pub demand: u16,
}

impl<N: Node, E: Send + Sync> Packing<N, E> {
    pub fn move_list(&self) -> Result<Arc<MoveList<()>>, OutOfMemory> {
        let moves = |node| {
            let from = self.rows.row_layers(node);
            let pack = move |outcome: (_, _)| (self.pack(from, outcome, |_| ()), outcome.1);
            let moves = possible_moves(&self.graph, &self.limits, node, from);
            moves.map(move |outcomes| outcomes.map(pack))
        };
        Ok(Arc::new(self.list_moves(moves)?))
    }

    /// The list of the moves of each node with a row. `moves_of` can leave out moves that the node has in
    /// the graph, but it must not add others.
    pub fn list_moves<W: Copy + Send + Sync, I: IntoIterator<Item = Move<W>>>(
        &self,
        moves_of: impl Fn(NodeId) -> I + Sync,
    ) -> Result<MoveList<W>, OutOfMemory> {
        let Parts { moves, memory, .. } = &*self.graph.parts;
        let parts = self.rows.nodes.par_chunks(NODES_PER_TASK).map(|nodes| {
            let all = nodes.iter().flat_map(|&node| moves.of(node));
            let is_pair = |outcomes: &&Outcomes<_>| matches!(outcomes, Outcomes::Worst(_));
            let pairs = all.clone().filter(is_pair).count();
            let mut part = MoveList::with_room(memory, nodes.len(), [all.count() - pairs, pairs])?;
            for &node in nodes {
                part.push_row(moves_of(node));
            }
            Ok(part)
        });
        let parts: Vec<_> = parts.collect::<Result<_, OutOfMemory>>()?;
        MoveList::concat(memory, &parts)
    }

    /// The number of moves that a fill reads in one row for each amount of budget. A move with two
    /// outcomes counts twice.
    pub fn move_count_of(&self, node: NodeId) -> usize {
        let moves = possible_moves(&self.graph, &self.limits, node, self.rows.row_layers(node));
        moves.map(|outcomes| outcomes.as_slice().len()).sum()
    }

    fn child(&self, to: NodeId) -> Place {
        let child = self.rows.place(to);
        child.expect("a possible move stays in the scope")
    }

    /// The possible moves of a node, first those with one outcome and then those with two.
    pub fn moves_of<W: Copy>(
        &self,
        node: NodeId,
        from: NodeLayers,
        weight: impl Fn(EdgeId) -> W,
    ) -> Vec<Move<W>> {
        let pack = |outcome: (NodeId, EdgeId)| (self.pack(from, outcome, &weight), outcome.1);
        let moves = possible_moves(&self.graph, &self.limits, node, from);
        let is_single = |outcomes: &&Outcomes<_>| matches!(outcomes, Outcomes::Single(_));
        let single = moves.clone().filter(is_single);
        let moves = single.chain(moves.filter(|outcomes| !is_single(outcomes)));
        // The number of possible moves is not known, and a vector that grows is slow here.
        let mut packed = Vec::with_capacity(self.graph.parts.moves.of(node).len());
        packed.extend(moves.map(|outcomes| outcomes.map(pack)));
        packed
    }

    /// A move as the fill reads it, from a node with the layers `from`.
    pub fn pack<W>(
        &self,
        from: NodeLayers,
        (to, EdgeId(edge)): (NodeId, EdgeId),
        weight: impl Fn(EdgeId) -> W,
    ) -> Packed<W> {
        let (cost, cover) = self.limits[edge as usize];
        let child = self.child(to);
        Packed {
            child: Child::new(self.rows.fill_row(child), cover.end == End::Allowed),
            cost: cost.layers_between(from, child.layers),
            needs: cost.needs as u16 + from.shift,
            cover: cover.demand.clamp(0, self.demand.into()) as u16,
            weight: weight(EdgeId(edge)),
        }
    }
}
