//! The order in which a table is filled, and the layers that each node needs.
use crate::{
    BuildError, Graph, Node, Refusal,
    graph::{EdgeId, NODES_PER_TASK, NodeId, Outcomes},
    memory::{Buffer, MemoryBudget, OutOfMemory},
};
use rayon::prelude::*;
use std::{hash::Hash, iter::repeat_n, num::NonZeroUsize};

/// What a move takes from the budget.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cost {
    pub(crate) spends: i32,
    pub(crate) needs: i32,
}

impl Cost {
    /// A negative cost gives budget back. Such a move still needs a budget of at least 0.
    pub fn new(spends: i32) -> Self {
        Self {
            spends,
            needs: spends.max(0),
        }
    }

    /// The least budget that must be available for the move, if that is more than it spends.
    #[must_use]
    pub fn needs(self, budget: i32) -> Self {
        Self {
            needs: self.needs.max(budget),
            ..self
        }
    }

    /// The number of layers between a node and the child that a move with this cost leads to.
    pub(crate) fn layers_between(self, from: NodeLayers, child: NodeLayers) -> u16 {
        (self.spends + i32::from(from.shift) - i32::from(child.shift)) as u16
    }
}

/// When a walk is complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Complete {
    /// The demand is covered. Budget can be left.
    WithLeftovers,
    /// The demand is covered and the budget is spent.
    Exactly,
    /// At any time. A demand that is left does not matter, so every position has a complete walk.
    Whenever,
}

impl Complete {
    /// Whether a position with more budget is always at least as good. If not, a move that costs less
    /// is not a better move.
    pub fn more_budget_helps(self) -> bool {
        match self {
            Self::WithLeftovers | Self::Whenever => true,
            Self::Exactly => false,
        }
    }
}

/// Which cells the table must have.
#[derive(Clone, Copy, Debug)]
pub enum Scope {
    /// Those that a walk from the root with this budget can read.
    FromRoot(u16),
    /// All nodes with every budget up to this one, for a solver that reads the root with every
    /// budget. After a refund, a walk can have more, so the table also has what such a walk reads.
    Everything(u16),
}

/// The order in which a table is filled. The time of a position is its budget plus a key of its node,
/// and every move must lead to an earlier time. `Graph::schedule` checks this for every move.
///
/// The table has a layer for each time, so small keys keep it small.
#[derive(Clone, Copy, Debug)]
pub struct Time<K> {
    key: K,
}

impl Time<()> {
    /// The time is the budget. Every move must spend some.
    pub fn budget<N>() -> Time<impl Fn(&N) -> u16> {
        Self::budget_plus(|_: &N| 0)
    }

    /// For a graph with moves that cost nothing or give budget back. `key` must fall by more than such
    /// a move gives back. For example, skipping an item for free leaves one fewer item to consider.
    pub fn budget_plus<N, K: Fn(&N) -> u16>(key: K) -> Time<K> {
        Time { key }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct NodeLayers {
    /// The layer of budget 0. This is the key of the node, see `Time`.
    pub shift: u16,
    /// The highest layer that the table has for the node.
    pub last: u16,
}

impl NodeLayers {
    /// The layer of the node with this budget, or `None` if the table does not have it.
    #[inline]
    pub fn layer(self, budget: usize) -> Option<usize> {
        let layer = budget.checked_add(self.shift.into())?;
        (layer <= self.last.into()).then_some(layer)
    }
}

impl<N: Node, E: Send + Sync> Graph<N, E> {
    pub(crate) fn schedule(
        &self,
        scope: Scope,
        complete: Complete,
        time: Time<impl Fn(&N) -> u16>,
        cost: impl Fn(EdgeId) -> Cost + Sync,
    ) -> Result<Schedule<N, E>, BuildError> {
        let mut edges = (0..self.parts.edges.len() as u32).map(EdgeId);
        if complete == Complete::Exactly && edges.any(|edge| cost(edge).spends <= 0) {
            return Err(Refusal::RefundWithExactBudget.into());
        }
        let memory = &self.parts.memory;
        let nodes = self.parts.nodes.iter();
        let shifts = memory.collect(nodes.map(|node| i64::from((time.key)(node))))?;
        let budget_order = shifts.iter().all(|&shift| shift == 0);
        // In budget order, the positive spends required for exact completion already prove descent.
        if !budget_order || complete != Complete::Exactly {
            self.check_order(&shifts, &cost)?;
        }
        if complete == Complete::Exactly && !budget_order {
            return Err(Refusal::KeyWithExactBudget.into());
        }
        let (budget, shift) = match scope {
            Scope::FromRoot(budget) => (budget, shifts[0]),
            Scope::Everything(budget) => {
                let most = shifts.iter().copied().max();
                (budget, most.expect("a graph has a root"))
            }
        };
        // `Packed` has a `u16` for a cost.
        let last = u16::try_from(i64::from(budget) + shift).map_err(|_| Refusal::TooLarge)?;
        if last == u16::MAX {
            return Err(Refusal::TooLarge.into());
        }
        let starts = match scope {
            Scope::FromRoot(_) => 1,
            Scope::Everything(_) => shifts.len(),
        };
        let nodes = || memory.collect((0..self.parts.nodes.len() as u32).map(NodeId));
        let order = nodes()?;
        let starts = shifts[..starts]
            .iter()
            .map(|&shift| i64::from(budget) + shift);
        let node_layers = if budget_order && matches!(scope, Scope::Everything(_)) {
            let all = NodeLayers { shift: 0, last };
            memory.collect(shifts.iter().map(|_| Some(all)))?
        } else {
            layers_to_read(self, cost, &shifts, &order, starts)?
        };
        Ok(Schedule {
            graph: self.clone(),
            scope,
            complete,
            node_layers,
            layers: Layers {
                count: usize::from(last) + 1,
                shift: shift as usize,
            },
            reach_groups: nodes()?,
            order,
        })
    }
}

impl<N: Node, E: Send + Sync> Graph<N, E> {
    fn check_order(
        &self,
        shifts: &[i64],
        cost: impl Fn(EdgeId) -> Cost + Sync,
    ) -> Result<(), Refusal> {
        let wrong_move = |from: usize| {
            let moves = self.parts.moves.of(NodeId(from as u32)).iter();
            let mut outcomes = moves.flat_map(Outcomes::as_slice);
            outcomes.find_map(|&(NodeId(to), edge)| {
                let to = to as usize;
                let spends = i64::from(cost(edge).spends);
                let is_wrong = shifts[to] - spends >= shifts[from];
                is_wrong.then_some(Refusal::WrongOrder { from, to })
            })
        };
        let nodes = (0..shifts.len())
            .into_par_iter()
            .with_min_len(NODES_PER_TASK);
        nodes.find_map_first(wrong_move).map_or(Ok(()), Err)
    }
}

/// The layers of each node that a walk can read if it begins at one of the first nodes in the layer of
/// `starts`. After a refund, a walk can have more budget than at its start. A walk can make the moves
/// of a node and those of its owner.
pub(crate) fn layers_to_read<N, E>(
    graph: &Graph<N, E>,
    cost: impl Fn(EdgeId) -> Cost,
    shifts: &[i64],
    owners: &[NodeId],
    starts: impl Iterator<Item = i64>,
) -> Result<Buffer<Option<NodeLayers>>, OutOfMemory> {
    let memory = &graph.parts.memory;
    let mut last = memory.buffer(shifts.len())?;
    starts.for_each(|start| last.push(start));
    let mut budgets = last
        .iter()
        .zip(shifts)
        .map(|(&start, &shift)| start - shift);
    let first = budgets.next();
    let has_equal_budgets = budgets.all(|budget| Some(budget) == first);
    let mut edges = (0..graph.parts.edges.len() as u32).map(EdgeId);
    let last_layer = *last.iter().max().expect("a graph has a root");
    let mut waiting = Waiting::new(memory, last_layer)?;
    // If all nodes start with the same budget and no move gives budget back, then no walk has more
    // budget than at its start.
    if last.len() < shifts.len() || !has_equal_budgets || edges.any(|edge| cost(edge).spends < 0) {
        for (node, &layer) in last.iter().enumerate() {
            waiting.push(layer, node)?;
        }
    }
    // This is negative if no walk reaches the node.
    last.resize(shifts.len(), -1);
    // Every move leads to an earlier layer, so a node is first visited in its last layer.
    while let Some((layer, node)) = waiting.pop() {
        if layer < last[node] {
            continue;
        }
        let budget = layer - shifts[node];
        let NodeId(owner) = owners[node];
        let others: &[_] = if owner as usize == node {
            &[]
        } else {
            graph.parts.moves.of(NodeId(owner))
        };
        for outcomes in graph
            .parts
            .moves
            .of(NodeId(node as u32))
            .iter()
            .chain(others)
        {
            let outcomes = outcomes.as_slice();
            let is_possible = |&(_, edge): &_| i64::from(cost(edge).needs) <= budget;
            if !outcomes.iter().all(is_possible) {
                continue;
            }
            for &(NodeId(to), edge) in outcomes {
                let to = to as usize;
                let next = budget - i64::from(cost(edge).spends) + shifts[to];
                if next > last[to] {
                    last[to] = next;
                    waiting.push(next, to)?;
                }
            }
        }
    }
    drop(waiting);
    let layers = last.iter().zip(shifts).map(|(&last, &shift)| {
        let last = u16::try_from(last).ok()?;
        let shift = shift as u16;
        Some(NodeLayers { shift, last })
    });
    memory.collect(layers)
}

/// The nodes that `layers_to_read` still has to visit in each layer. A node can be in several layers.
struct Waiting {
    /// The number of the newest entry of each layer that is not done. The first entry has the number 1.
    newest: Buffer<Option<NonZeroUsize>>,
    /// A node, and the number of the entry that its layer got before this one.
    entries: Buffer<(usize, Option<NonZeroUsize>)>,
}

impl Waiting {
    fn new(memory: &MemoryBudget, last_layer: i64) -> Result<Self, OutOfMemory> {
        Ok(Self {
            newest: memory.collect(repeat_n(None, last_layer as usize + 1))?,
            entries: memory.buffer(0)?,
        })
    }

    /// `layer` must not be after the last one that `pop` returned.
    fn push(&mut self, layer: i64, node: usize) -> Result<(), OutOfMemory> {
        let newest = &mut self.newest[layer as usize];
        self.entries.push_or_grow((node, *newest))?;
        *newest = NonZeroUsize::new(self.entries.len());
        Ok(())
    }

    /// Remove a node of the last layer that has one.
    fn pop(&mut self) -> Option<(i64, usize)> {
        let layers = self.newest.iter().rposition(Option::is_some)? + 1;
        self.newest.truncate(layers);
        let newest = self.newest.last_mut()?;
        let (node, before) = self.entries[newest.as_ref()?.get() - 1];
        *newest = before;
        Some((layers as i64 - 1, node))
    }
}

/// The layers of a table. A node with budget `b` is in layer `NodeLayers::shift + b`.
#[derive(Clone, Copy)]
pub(crate) struct Layers {
    pub count: usize,
    /// The shift of the root with `Scope::FromRoot`, and the largest one with `Scope::Everything`.
    shift: usize,
}

impl Layers {
    /// The number of layers that a table with this budget has. This can be more than `count`.
    pub fn up_to(self, budget: u16) -> usize {
        usize::from(budget) + self.shift + 1
    }
}

/// The layers and row order shared by all demand resolutions.
pub(crate) struct Schedule<N, E> {
    pub graph: Graph<N, E>,
    pub scope: Scope,
    pub complete: Complete,
    /// The layers of each node, or `None` if no walk in the scope reaches it.
    pub node_layers: Buffer<Option<NodeLayers>>,
    pub layers: Layers,
    /// See `node_order`.
    pub order: Buffer<NodeId>,
    /// The first node of the group of each node, see `reach_group`.
    pub reach_groups: Buffer<NodeId>,
}

impl<N: Node, E: Send + Sync> Schedule<N, E> {
    pub fn memory(&self) -> &MemoryBudget {
        &self.graph.parts.memory
    }

    pub fn node_order<K: Ord + Send>(
        mut self,
        key: impl Fn(&N) -> K + Sync,
    ) -> Result<Self, OutOfMemory> {
        let nodes = &self.graph.parts.nodes;
        let _keys = (self.memory()).reserve(nodes.len() * size_of::<(K, usize)>())?;
        (self.order).par_sort_by_cached_key(|&NodeId(node)| key(&nodes[node as usize]));
        Ok(self)
    }

    pub fn reach_group<G: Copy + Eq + Hash>(
        self,
        group: impl Fn(&N) -> G,
    ) -> Result<Self, OutOfMemory> {
        let count = self.graph.parts.nodes.len();
        let mut first = self.memory().map(count)?;
        let mut reach_groups = self.memory().buffer(count)?;
        let nodes = (0..count as u32).map(NodeId);
        let nodes = nodes.zip(&self.graph.parts.nodes);
        for ((id, node), layers) in nodes.zip(&self.node_layers) {
            let shift = layers.map(|layers| layers.shift);
            reach_groups.push(first.get_or_insert((group(node), shift), id)?);
        }
        Ok(Self {
            reach_groups,
            ..self
        })
    }
}
