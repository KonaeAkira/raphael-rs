//! From a graph to a plan. Each stage fixes one part of a move, so a solver that tries several
//! values of a later part does the earlier work once.
use crate::{
    AtomicFlag, BuildError, Encoding, Graph, NoWalk, Node, Refusal,
    buffers::long_reads,
    fill::{MoveList, Moves, TASK_CELLS},
    graph::{EdgeId, KnownNode, Map, NODES_PER_TASK, NodeId, Outcomes, Parts},
    layout::{Layout, Strip},
    memory::{Buffer, MemoryBudget, OutOfMemory, Reservation, map_bytes},
    most_cover::{self, Merged, Reach},
    table::{NodeLayers, Place, Plan, Rows},
};
use rayon::prelude::*;
use rustc_hash::FxHasher;
use std::{
    hash::{Hash, Hasher},
    iter::{once, repeat_n},
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicU16, Ordering::Relaxed},
    },
};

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
    fn layers_between(self, from: NodeLayers, child: NodeLayers) -> u16 {
        (self.spends + i32::from(from.shift) - i32::from(child.shift)) as u16
    }
}

/// Whether a walk can end with a move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Allowed,
    Forbidden,
}

/// How much of the demand a move covers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cover {
    pub(crate) demand: i32,
    pub(crate) end: End,
}

impl Cover {
    pub fn new(demand: i32, end: End) -> Self {
        Self { demand, end }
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

/// The limits for work that is thrown away again. This does not limit the table.
pub struct Scratch<'a> {
    /// Work that needs more returns `Refusal::TooLarge`. It returns `Refusal::OutOfMemory` if the
    /// `MemoryBudget` has less, or if an allocation fails.
    pub bytes: usize,
    pub stop: &'a AtomicFlag,
}

impl Scratch<'_> {
    /// Do `work` with at most `bytes` of `memory`.
    pub(crate) fn run<T>(
        &self,
        memory: &MemoryBudget,
        work: impl FnOnce(&MemoryBudget) -> Result<T, BuildError>,
    ) -> Result<T, BuildError> {
        let part = memory.part(self.bytes);
        work(&part).map_err(|error| match error {
            BuildError::Refused(Refusal::OutOfMemory) if part.has_refused() => {
                Refusal::TooLarge.into()
            }
            error => error,
        })
    }
}

/// `read` for every edge, in the order of `EdgeId`.
pub(crate) fn read_edges<N: Node, E, T>(
    graph: &Graph<N, E>,
    read: impl Fn(&N, &E, &N) -> T,
) -> Result<Buffer<T>, OutOfMemory> {
    let mut all = graph.parts.memory.buffer(graph.parts.edges.len())?;
    for (from, moves) in graph.nodes() {
        for outcomes in moves {
            outcomes.map(|(to, edge)| all.push(read(from, edge, to)));
        }
    }
    Ok(all)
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
fn layers_to_read<N, E>(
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
    graph: Graph<N, E>,
    scope: Scope,
    complete: Complete,
    /// The layers of each node, or `None` if no walk in the scope reaches it.
    node_layers: Buffer<Option<NodeLayers>>,
    layers: Layers,
    /// See `node_order`.
    order: Buffer<NodeId>,
    /// The first node of the group of each node, see `reach_group`.
    reach_groups: Buffer<NodeId>,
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

    pub fn reach_group<G: Eq + Hash>(self, group: impl Fn(&N) -> G) -> Result<Self, OutOfMemory> {
        let count = self.graph.parts.nodes.len();
        let _counted = (self.memory()).reserve(map_bytes::<(G, Option<u16>), NodeId>(count))?;
        let mut first = Map::default();
        first.try_reserve(count)?;
        let nodes = (0..count as u32).map(NodeId);
        let nodes = nodes.zip(&self.graph.parts.nodes);
        let groups = nodes.zip(&self.node_layers).map(|((id, node), layers)| {
            let shift = layers.map(|layers| layers.shift);
            *first.entry((group(node), shift)).or_insert(id)
        });
        Ok(Self {
            reach_groups: self.memory().collect(groups)?,
            ..self
        })
    }

    pub fn layout(
        &self,
        demand: u16,
        scratch: &Scratch<'_>,
        limits: Arc<Buffer<(Cost, Cover)>>,
    ) -> Result<Shape<N, E>, BuildError> {
        debug_assert_eq!(limits.len(), self.graph.parts.edges.len());
        let memory = self.memory();
        let owners = memory.collect((0..self.graph.parts.nodes.len() as u32).map(NodeId))?;
        let nodes = &self.graph.parts.node_map;
        let rows = |order: &[NodeId]| {
            let order = order.iter().copied();
            Rows::new(memory, nodes, &owners, &self.node_layers, order)
        };
        let rows = match self.scope {
            Scope::FromRoot(_) => rows(&self.fill_order(&limits)?)?,
            Scope::Everything(_) => rows(&self.order)?,
        };
        let packing = Packing {
            graph: self.graph.clone(),
            rows: Arc::new(rows),
            limits,
            demand,
        };
        let layout = match (self.scope, self.complete) {
            (Scope::Everything(_), _) | (_, Complete::Whenever) => packing
                .rows
                .layout(repeat_n(Strip::up_to(demand.into()), self.layers.count)),
            (Scope::FromRoot(_), _) => {
                let strips =
                    scratch.run(memory, |memory| self.strips(&packing, memory, scratch.stop))?;
                packing.rows.layout(strips.into_iter())
            }
        };
        Ok(Shape {
            packing,
            _counted: memory.reserve(layout.bytes())?,
            layout,
            scope: self.scope,
            complete: self.complete,
            layers: self.layers,
            owners,
            shared_moves: None,
        })
    }

    /// The nodes in the scope, in the order in which their rows are filled. Put the rows that expensive
    /// moves read first.
    fn fill_order(&self, limits: &[(Cost, Cover)]) -> Result<Buffer<NodeId>, OutOfMemory> {
        let memory = self.memory();
        let layers = |NodeId(node): NodeId| self.node_layers[node as usize];
        let costs = |node: usize| {
            let node = NodeId(node as u32);
            let moves = layers(node).map(|from| {
                let moves = possible_moves(&self.graph, limits, node, from);
                let outcomes = moves.flat_map(Outcomes::as_slice);
                outcomes.map(move |&(to, EdgeId(edge))| {
                    let child = layers(to).expect("a possible move stays in the scope");
                    (to.0, limits[edge as usize].0.layers_between(from, child))
                })
            });
            moves.into_iter().flatten()
        };
        let count = self.node_layers.len();
        // The costs of all nodes, those of the nodes in the scope, and the copy that `long_reads` sorts.
        let _counted = memory.reserve(3 * count * size_of::<u16>())?;
        let highest = highest_costs(count, costs);
        let in_scope = self.order.iter().filter(|&&node| layers(node).is_some());
        let mut reads = Vec::with_capacity(count);
        reads.extend((in_scope.clone()).map(|&NodeId(node)| highest[node as usize]));
        let is_long = long_reads(&reads);
        let mut order = memory.buffer(reads.len())?;
        for long in [true, false] {
            let nodes = (in_scope.clone().enumerate()).filter(|&(row, _)| is_long(row) == long);
            nodes.for_each(|(_, &node)| order.push(node));
        }
        Ok(order)
    }

    /// The demands of each layer that a walk from the root needs.
    fn strips(
        &self,
        packing: &Packing<N, E>,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
    ) -> Result<Vec<Strip>, BuildError> {
        let nodes = &packing.rows.nodes;
        // Only the root reaches the last layer, so storage order puts it first as `Merged` requires.
        let rows = &packing.rows.stored;
        let outcomes_of = |node| -> usize {
            let moves = packing.graph.parts.moves.of(node).iter();
            moves.map(|outcomes| outcomes.as_slice().len()).sum()
        };
        let outcomes = nodes.iter().map(|&node| outcomes_of(node)).sum();
        let _merged = memory.reserve(Merged::most_bytes(rows.len(), outcomes))?;
        let groups = rows.iter().map(|&row| {
            let NodeId(node) = nodes[row as usize];
            let group = self.reach_groups[node as usize];
            (most_cover::RowId(row as usize), group)
        });
        let moves_of = |most_cover::RowId(row)| {
            let node = nodes[row];
            let layers = packing.rows.row_layers(node);
            let moves = possible_moves(&packing.graph, &packing.limits, node, layers);
            let outcomes = moves.flat_map(Outcomes::as_slice);
            outcomes.map(move |&outcome| {
                let packed = packing.pack(layers, outcome, |_| ());
                most_cover::Move {
                    child: most_cover::RowId(packed.child.row() as usize),
                    cover: packed.cover,
                    cost: packed.cost,
                    needs: packed.needs,
                }
            })
        };
        let merged = Merged::new(groups, moves_of);
        let reach = Reach::new(&merged, self.layers.count - 1, memory, stop)?;
        let strips = reach.strips(packing.demand.into());
        strips.ok_or(BuildError::NoWalk(NoWalk(())))
    }
}

/// Everything about a table except what its moves are worth.
pub struct Shape<N, E> {
    packing: Packing<N, E>,
    scope: Scope,
    complete: Complete,
    layers: Layers,
    /// The cells of a table in which no layers share cells.
    layout: Layout,
    /// The memory of `layout`.
    _counted: Reservation,
    /// The node whose row each node reads.
    owners: Buffer<NodeId>,
    /// The moves with `MoveStorage::SharedShape`.
    shared_moves: Option<Arc<MoveList<()>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveStorage {
    /// Each plan has its own finished moves, without the beaten ones.
    Own,
    /// The plans of a shape share all moves, and each plan has only its weights. This keeps the
    /// beaten moves, because other weights can beat other moves. `Growing::best_walk` can then return
    /// another walk with the same score.
    SharedShape,
}

impl<N: Node, E: Send + Sync> Shape<N, E> {
    /// Lever, speed and memory only.
    pub fn move_storage(self, storage: MoveStorage) -> Result<Self, OutOfMemory> {
        let shared_moves = match storage {
            MoveStorage::Own => None,
            MoveStorage::SharedShape => Some(self.packing.move_list()?),
        };
        Ok(Self {
            shared_moves,
            ..self
        })
    }

    /// The memory of this shape, without `cost_and_cover_bytes`. With `MoveStorage::SharedShape`, this
    /// has the moves of all its tables. `Table::shared_bytes` is a part of it.
    pub fn bytes(&self) -> usize {
        let moves = self.shared_moves.as_ref().map_or(0, |moves| moves.bytes());
        self.owners.bytes() + self.packing.rows.bytes() + self.layout.bytes() + moves
    }

    /// The memory of the costs and the covers. All shapes that `stand_in` makes from the same
    /// shape share it, so a solver that adds up several shapes counts it once.
    pub fn cost_and_cover_bytes(&self) -> usize {
        self.packing.limits.bytes()
    }

    /// Where the tables have a node, or `None` if no walk in the scope reaches it. The place is valid
    /// for every table of this shape, so a search can find it once and then read many tables.
    pub fn place(&self, node: KnownNode) -> Option<Place> {
        self.packing.rows.place(self.packing.rows.node_map.id(node))
    }

    /// The memory of only the cells of a table with `Plan::share_budgets(amounts)`. A solver can use this
    /// to refuse a table before `earns`.
    pub fn cell_bytes<C: Encoding>(&self, amounts: NonZeroUsize) -> usize {
        let layout = self.layout.share(amounts);
        let cells = layout.group_cells().fold(0, usize::saturating_add);
        cells.saturating_mul(size_of::<C::Cell>())
    }

    /// At least the cell updates that fill a table up to `budget`. This includes the moves that `earns`
    /// drops with `MoveStorage::Own`.
    pub fn update_count(&self, budget: u16) -> u64 {
        let filled = self.layers.up_to(budget).min(self.layers.count);
        let packing = &self.packing;
        let rows = packing.rows.nodes.iter().zip(&packing.rows.last);
        let rows = rows.map(|(&node, &last)| (last, packing.move_count_of(node)));
        self.layout.updates(filled, rows)
    }

    /// The most cells that a table has for one amount of budget. A solver uses this to decide how many
    /// tables it wants.
    pub fn cells_per_budget(&self) -> usize {
        let cells = self.layout.group_cells().max();
        cells.expect("a table has a layer")
    }

    /// CLAIM by the solver: `stand_in(s)` is worth at least as much as `s`. The row of `s` is
    /// dropped, and its lookups read the row of `stand_in(s)`. If the claim is wrong, the bound is too
    /// low and the solver can lose the best walk. A node keeps its row if the graph does not have
    /// its stand-in, or if the stand-in has another offset in the fill order.
    ///
    /// The claim can depend on the weights. In a debug build `earns` checks that a move of the
    /// stand-in beats each move of `s`. It compares the costs before the shifts, and the children
    /// after both are replaced by their own stand-ins.
    ///
    /// # Panics
    ///
    /// Panics if a stand-in has another node as its own stand-in. Panics with `from_root`,
    /// because a stand-in can cover more than its node and then need other demands.
    pub fn stand_in(&self, stand_in: impl Fn(&N) -> N) -> Result<Self, OutOfMemory> {
        let has_all_demands = matches!(self.scope, Scope::Everything(_));
        assert!(
            has_all_demands,
            "a stand-in needs a recurrence over `all` nodes"
        );
        let packing = &self.packing;
        let shift = |node| packing.rows.place(node).map(|place| place.layers.shift);
        let find = |node: NodeId| {
            let stand_in = packing
                .graph
                .find(&stand_in(&packing.graph.parts.nodes[node.0 as usize]));
            let stand_in = stand_in.map(|stand_in| {
                let NodeId(stand_in) = packing.graph.parts.node_map.id(stand_in);
                self.owners[stand_in as usize]
            });
            // All nodes that share a row have the same shift.
            let stand_in = stand_in.filter(|&stand_in| shift(stand_in) == shift(node));
            stand_in.unwrap_or(node)
        };
        let memory = &packing.graph.parts.memory;
        let owners = memory.collect(self.owners.iter().map(|&owner| find(owner)))?;
        for &NodeId(owner) in &owners {
            let is_last = owners[owner as usize] == NodeId(owner);
            assert!(is_last, "a stand-in has another node as its own stand-in");
        }
        // After a refund, a node can have more budget than its stand-in had before, and then the nodes
        // after the stand-in need more layers too.
        let layers = packing.rows.places.iter().map(|place| {
            let place = place.expect("a recurrence over `all` nodes has every node");
            place.layers
        });
        let shifts = memory.collect(layers.clone().map(|layers| layers.shift.into()))?;
        let starts = layers.map(|layers| layers.last.into());
        let cost = |EdgeId(edge)| packing.limits[edge as usize].0;
        let node_layers = layers_to_read(&packing.graph, cost, &shifts, &owners, starts)?;
        self.with_owners(owners, &node_layers)
    }

    /// The same shape, but each node reads the row of its owner.
    fn with_owners(
        &self,
        owners: Buffer<NodeId>,
        node_layers: &[Option<NodeLayers>],
    ) -> Result<Self, OutOfMemory> {
        let packing = &self.packing;
        let Parts {
            node_map, memory, ..
        } = &*packing.graph.parts;
        let order = packing.rows.nodes.iter().copied();
        let rows = Rows::new(memory, node_map, &owners, node_layers, order)?;
        let layout = rows.layout(self.layout.layers.iter().map(|layer| layer.needed));
        let shape = Self {
            _counted: memory.reserve(layout.bytes())?,
            layout,
            packing: Packing {
                graph: packing.graph.clone(),
                rows: Arc::new(rows),
                limits: Arc::clone(&packing.limits),
                demand: packing.demand,
            },
            scope: self.scope,
            complete: self.complete,
            layers: self.layers,
            owners,
            shared_moves: None,
        };
        match self.shared_moves {
            Some(_) => shape.move_storage(MoveStorage::SharedShape),
            None => Ok(shape),
        }
    }

    /// Fix what the moves are worth and how a cell stores it. The plan does not need the graph, which
    /// can be dropped before the table is filled.
    ///
    /// This drops beaten moves. The others stay in the order that they have in the graph, and
    /// the first one of equal moves stays. `Growing::best_walk` depends on this order.
    pub fn earns<C: Encoding>(
        &self,
        cells: C,
        score: impl Fn(&E) -> C::Score + Sync,
    ) -> Result<Plan<N, C>, BuildError> {
        let packing = &self.packing;
        let Parts { edges, memory, .. } = &*packing.graph.parts;
        let weights = memory.collect(edges.iter().map(|edge| cells.weight(score(edge))))?;
        let weight = |EdgeId(edge)| weights[edge as usize];
        let moves_of = |node| packing.moves_of(node, packing.rows.row_layers(node), weight);
        if cfg!(debug_assertions) {
            let nodes = (0..).map(NodeId).zip(&self.owners);
            let in_scope = nodes.filter_map(|(node, &owner)| {
                let place = packing.rows.place(node)?;
                Some((node, owner, place.layers))
            });
            for (node, owner, layers) in in_scope {
                let better = moves_of(owner);
                for m in packing.moves_of(node, layers, weight) {
                    let is_beaten = better
                        .iter()
                        .any(|other| other.beats(&m, self.complete, cells));
                    assert!(is_beaten, "a stand-in is worse than its node");
                }
            }
        }
        let possible = (packing.rows.nodes.iter())
            .flat_map(|&node| {
                possible_moves(
                    &packing.graph,
                    &packing.limits,
                    node,
                    packing.rows.row_layers(node),
                )
            })
            .flat_map(Outcomes::as_slice)
            .map(|&(_, edge)| weight(edge));
        // Every move costs at least one layer. The weights of all edges are next to each other, so check
        // those first.
        let most_moves = self.layers.count - 1;
        if !cells.has_headroom(most_moves, weights.iter().copied())
            && !cells.has_headroom(most_moves, possible)
        {
            return Err(Refusal::NoHeadroom.into());
        }
        let moves = match &self.shared_moves {
            Some(list) => Moves::shared(memory, list, weight)?,
            None => {
                let moves = |node| without_beaten(&moves_of(node), self.complete, cells);
                Moves::Own(packing.list_moves(moves)?)
            }
        };
        Ok(Plan {
            cells,
            complete: self.complete,
            moves: Arc::new(moves),
            rows: Arc::clone(&packing.rows),
            layers: self.layers,
            layout: self.layout.clone(),
            most_demand: packing.demand.into(),
            window: Arc::default(),
            task_cells: TASK_CELLS,
            memory: memory.clone(),
        })
    }
}

/// The moves of a node that the last one of `layers` has the budget for.
fn possible_moves<'a, N, E>(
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
struct Packing<N, E> {
    graph: Graph<N, E>,
    /// Every plan and table of a shape uses the same rows.
    rows: Arc<Rows<N>>,
    /// Each edge's cost and cover. Stand-ins share the original limits.
    limits: Arc<Buffer<(Cost, Cover)>>,
    demand: u16,
}

impl<N: Node, E: Send + Sync> Packing<N, E> {
    fn move_list(&self) -> Result<Arc<MoveList<()>>, OutOfMemory> {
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
    fn list_moves<W: Copy + Send + Sync, I: IntoIterator<Item = Move<W>>>(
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
    fn move_count_of(&self, node: NodeId) -> usize {
        let moves = possible_moves(&self.graph, &self.limits, node, self.rows.row_layers(node));
        moves.map(|outcomes| outcomes.as_slice().len()).sum()
    }

    fn child(&self, to: NodeId) -> Place {
        let child = self.rows.place(to);
        child.expect("a possible move stays in the scope")
    }

    /// The possible moves of a node, first those with one outcome and then those with two.
    fn moves_of<W: Copy>(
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
    fn pack<W>(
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

/// Classes of nodes.
pub(crate) struct Classes {
    /// The class of each node.
    pub of_nodes: Buffer<u32>,
    /// The first node of each class. These are in ascending order.
    pub firsts: Buffer<usize>,
}

/// The nodes of a class have equal keys. Each node with `is_alone` gets its own class, and its key is
/// not read.
pub(crate) fn split<I: Iterator<Item: Eq + Hash>>(
    memory: &MemoryBudget,
    nodes: usize,
    is_alone: impl Fn(usize) -> bool,
    key: impl Fn(usize) -> I + Sync,
) -> Result<Classes, OutOfMemory> {
    let others = (0..nodes).filter(|&node| !is_alone(node));
    // The nodes that do not have their class yet, and the hashes of their keys.
    let mut open = memory.buffer(others.clone().count())?;
    others.for_each(|node| open.push((node, 0)));
    open.par_iter_mut().for_each(|(node, hash)| {
        let mut hasher = FxHasher::default();
        key(*node).for_each(|part| part.hash(&mut hasher));
        *hash = hasher.finish();
    });
    let _counted = memory.reserve(map_bytes::<u64, usize>(open.len()))?;
    let mut found: Map<u64, usize> = Map::default();
    found.try_reserve(open.len())?;
    // The first node of the class of each node. Below, its class.
    let mut of_nodes = memory.collect(0..nodes as u32)?;
    while !open.is_empty() {
        for (node, hash) in open.iter_mut() {
            of_nodes[*node] = *found.entry(*hash).or_insert(*node) as u32;
            // Different keys can have the same hash. Those nodes look for their class at the next one.
            *hash = hash.wrapping_add(1);
        }
        let mut differs = memory.buffer(open.len())?;
        differs.par_extend(open.par_iter().map(|&(node, _)| {
            let first = of_nodes[node] as usize;
            first != node && !key(node).eq(key(first))
        }));
        let mut differs = differs.iter();
        open.retain(|_| differs.next() == Some(&true));
    }
    let count = (0..).zip(&of_nodes).filter(|(node, first)| node == *first);
    let mut firsts = memory.buffer(count.count())?;
    for node in 0..nodes {
        let first = of_nodes[node] as usize;
        of_nodes[node] = if first == node {
            firsts.push(node);
            firsts.len() as u32 - 1
        } else {
            of_nodes[first]
        };
    }
    Ok(Classes { of_nodes, firsts })
}

/// Split the classes of `split` until the moves of the nodes of a class lead to nodes of the same
/// classes. `children` has the nodes that the moves of a node lead to.
pub(crate) fn split_by_children<I: Iterator<Item = NodeId>>(
    memory: &MemoryBudget,
    mut classes: Classes,
    children: impl Fn(usize) -> I + Sync,
) -> Result<Classes, OutOfMemory> {
    loop {
        let Classes { of_nodes, firsts } = &classes;
        let mut sizes = memory.zeroed::<u32>(firsts.len())?;
        for &class in of_nodes {
            sizes[class as usize] += 1;
        }
        // A class with one node cannot be split.
        let is_alone = |node: usize| sizes[of_nodes[node] as usize] == 1;
        let key = |node| {
            let children = children(node).map(|NodeId(to)| of_nodes[to as usize]);
            once(of_nodes[node]).chain(children)
        };
        let next = split(memory, of_nodes.len(), is_alone, key)?;
        let is_stable = next.firsts.len() == firsts.len();
        classes = next;
        if is_stable {
            return Ok(classes);
        }
    }
}

/// What the fill reads about a move, and its edge.
pub(crate) type Move<W> = Outcomes<(Packed<W>, EdgeId)>;

/// The highest cost of the moves that read each row. `reads` has the row that each move of a row reads
/// and the cost of the move.
pub(crate) fn highest_costs<I: Iterator<Item = (u32, u16)>>(
    rows: usize,
    reads: impl Fn(usize) -> I + Sync,
) -> Vec<u16> {
    let highest: Vec<_> = (0..rows).map(|_| AtomicU16::new(0)).collect();
    let parts = (0..rows).into_par_iter().with_min_len(1 << 12);
    parts.for_each(|from| {
        for (row, cost) in reads(from) {
            let highest = &highest[row as usize];
            // Most moves do not change the cost, and reading it is faster than writing.
            if highest.load(Relaxed) < cost {
                highest.fetch_max(cost, Relaxed);
            }
        }
    });
    highest.into_iter().map(AtomicU16::into_inner).collect()
}

/// The moves that no other one beats. The first one of equal moves stays.
fn without_beaten<C: Encoding>(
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

impl<T> Outcomes<T> {
    pub(crate) fn as_slice(&self) -> &[T] {
        match self {
            Self::Single(outcome) => std::slice::from_ref(outcome),
            Self::Worst(pair) => pair,
        }
    }
}
