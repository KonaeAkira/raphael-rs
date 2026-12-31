//! From a graph to a plan. Each stage fixes one part of a move, so a solver that tries several
//! values of a later part does the earlier work once.
use crate::{
    AtomicFlag, BuildError, Encoding, Graph, NoWalk, Node, Refusal,
    buffers::long_reads,
    fill::{MoveList, Moves, TASK_CELLS},
    graph::{EdgeId, KnownNode, Map, NodeId, Outcomes},
    layout::{Layout, Strip},
    memory::vec_bytes,
    most_cover::{self, Merged, Reach},
    table::{NodeLayers, Place, Plan, Rows},
};
use rayon::prelude::*;
use rustc_hash::FxHasher;
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    hash::{Hash, Hasher},
    iter::{once, repeat_n},
    num::NonZeroUsize,
    sync::Arc,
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
    pub bytes: usize,
    pub stop: &'a AtomicFlag,
}

/// `read` for every edge, in the order of `EdgeId`.
pub(crate) fn read_edges<N: Node, E, T>(
    graph: &Graph<N, E>,
    read: impl Fn(&N, &E, &N) -> T,
) -> Vec<T> {
    let mut all = Vec::with_capacity(graph.parts.edges.len());
    for (from, moves) in graph.nodes() {
        for outcomes in moves {
            outcomes.map(|(to, edge)| all.push(read(from, edge, to)));
        }
    }
    all
}

impl<N: Node, E> Graph<N, E> {
    pub(crate) fn schedule(
        &self,
        scope: Scope,
        complete: Complete,
        time: Time<impl Fn(&N) -> u16>,
        cost: impl Fn(EdgeId) -> Cost,
    ) -> Result<Schedule<N, E>, BuildError> {
        let mut edges = (0..self.parts.edges.len() as u32).map(EdgeId);
        if complete == Complete::Exactly && edges.any(|edge| cost(edge).spends <= 0) {
            return Err(Refusal::RefundWithExactBudget.into());
        }
        let shifts: Vec<_> = self
            .parts
            .nodes
            .iter()
            .map(|node| i64::from((time.key)(node)))
            .collect();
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
        let nodes: Vec<_> = (0..self.parts.nodes.len() as u32).map(NodeId).collect();
        let starts = shifts[..starts]
            .iter()
            .map(|&shift| i64::from(budget) + shift);
        let node_layers = if budget_order && matches!(scope, Scope::Everything(_)) {
            vec![Some(NodeLayers { shift: 0, last }); nodes.len()]
        } else {
            layers_to_read(self, cost, &shifts, &nodes, starts)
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
            order: nodes.clone(),
            reach_groups: nodes,
        })
    }
}

impl<N: Node, E> Graph<N, E> {
    fn check_order(&self, shifts: &[i64], cost: impl Fn(EdgeId) -> Cost) -> Result<(), Refusal> {
        for (from, moves) in self.parts.moves.iter().enumerate() {
            for &(NodeId(to), edge) in moves.iter().flat_map(Outcomes::as_slice) {
                let to = to as usize;
                let spends = i64::from(cost(edge).spends);
                if shifts[to] - spends >= shifts[from] {
                    return Err(Refusal::WrongOrder { from, to });
                }
            }
        }
        Ok(())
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
) -> Vec<Option<NodeLayers>> {
    let mut last: Vec<_> = starts.collect();
    let mut budgets = last
        .iter()
        .zip(shifts)
        .map(|(&start, &shift)| start - shift);
    let first = budgets.next();
    let has_equal_budgets = budgets.all(|budget| Some(budget) == first);
    let mut edges = (0..graph.parts.edges.len() as u32).map(EdgeId);
    let mut found = BinaryHeap::new();
    // If all nodes start with the same budget and no move gives budget back, then no walk has more
    // budget than at its start.
    if last.len() < shifts.len() || !has_equal_budgets || edges.any(|edge| cost(edge).spends < 0) {
        found.extend(last.iter().copied().zip(0..));
    }
    // This is negative if no walk reaches the node.
    last.resize(shifts.len(), -1);
    // Every move leads to an earlier layer, so a node that comes from the heap has its last layer.
    while let Some((layer, node)) = found.pop() {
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
                    found.push((next, to));
                }
            }
        }
    }
    let layers = last.iter().zip(shifts).map(|(&last, &shift)| {
        let last = u16::try_from(last).ok()?;
        let shift = shift as u16;
        Some(NodeLayers { shift, last })
    });
    layers.collect()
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
    node_layers: Vec<Option<NodeLayers>>,
    layers: Layers,
    /// See `node_order`.
    order: Vec<NodeId>,
    /// The first node of the group of each node, see `reach_group`.
    reach_groups: Vec<NodeId>,
}

impl<N: Node, E: Send + Sync> Schedule<N, E> {
    pub fn node_order<K: Ord>(mut self, key: impl Fn(&N) -> K) -> Self {
        let nodes = &self.graph.parts.nodes;
        (self.order).sort_by_cached_key(|&NodeId(node)| key(&nodes[node as usize]));
        self
    }

    pub fn reach_group<G: Eq + Hash>(self, group: impl Fn(&N) -> G) -> Self {
        let mut first = Map::default();
        let nodes = (0..).map(NodeId).zip(&self.graph.parts.nodes);
        let groups = nodes.zip(&self.node_layers).map(|((id, node), layers)| {
            let shift = layers.map(|layers| layers.shift);
            *first.entry((group(node), shift)).or_insert(id)
        });
        Self {
            reach_groups: groups.collect(),
            ..self
        }
    }

    pub fn layout(
        &self,
        demand: u16,
        scratch: &Scratch<'_>,
        limits: Arc<Vec<(Cost, Cover)>>,
    ) -> Result<Shape<N, E>, BuildError> {
        let shape = self.shape(demand, limits);
        // With `Complete::Whenever`, no position is without a complete walk.
        match (self.scope, self.complete) {
            (Scope::Everything(_), _) | (_, Complete::Whenever) => Ok(shape),
            (Scope::FromRoot(_), _) => {
                let strips = self.strips(&shape, scratch)?;
                let layout = shape.rows.layout(strips.into_iter());
                Ok(Shape { layout, ..shape })
            }
        }
    }

    /// The demands of each layer that a walk from the root needs.
    fn strips(&self, shape: &Shape<N, E>, scratch: &Scratch<'_>) -> Result<Vec<Strip>, BuildError> {
        // Every node still has a row of its own.
        let nodes = &shape.rows.nodes;
        let mut rows: Vec<_> = (0..nodes.len()).collect();
        // The root is the only node with the last layer, so it is the first one. `Merged::new` needs fewer
        // rounds if most moves lead to later rows.
        rows.sort_by_key(|&row| Reverse(shape.rows.last[row]));
        let moves = |row: usize| {
            let layers = shape.rows.row_layers(nodes[row]);
            let all = shape.graph.parts.moves.of(nodes[row]);
            let mut packed = Vec::with_capacity(2 * all.len());
            for outcomes in shape.possible_moves(nodes[row], layers) {
                packed.extend(outcomes.as_slice().iter().map(|&outcome| {
                    let packed = shape.pack(layers, outcome, |_| ());
                    most_cover::Move {
                        child: most_cover::RowId(packed.child.row() as usize),
                        cover: packed.cover,
                        cost: packed.cost,
                        needs: packed.needs,
                    }
                }));
            }
            packed
        };
        let moves: Vec<_> = rows.par_iter().map(|&row| moves(row)).collect();
        let merged = Merged::new(rows.iter().zip(&moves).map(|(&row, moves)| {
            let NodeId(node) = nodes[row];
            let group = self.reach_groups[node as usize];
            (most_cover::RowId(row), group, moves.iter().copied())
        }));
        drop((rows, moves));
        let reach = Reach::new(&merged, self.layers.count - 1, scratch)?;
        let strips = reach.strips(shape.demand.into());
        strips.ok_or(BuildError::NoWalk(NoWalk(())))
    }

    fn shape(&self, demand: u16, limits: Arc<Vec<(Cost, Cover)>>) -> Shape<N, E> {
        debug_assert_eq!(limits.len(), self.graph.parts.edges.len());
        let owners: Vec<_> = (0..self.graph.parts.nodes.len() as u32)
            .map(NodeId)
            .collect();
        let order = self.order.iter().copied();
        let rows = Rows::new(
            &self.graph.parts.node_map,
            &owners,
            &self.node_layers,
            order,
        );
        let strips = repeat_n(Strip::up_to(demand.into()), self.layers.count);
        let shape = Shape {
            layout: rows.layout(strips),
            rows: Arc::new(rows),
            graph: self.graph.clone(),
            scope: self.scope,
            complete: self.complete,
            limits,
            layers: self.layers,
            demand,
            owners,
            shared_moves: None,
        };
        shape.sort_rows()
    }
}

/// Everything about a table except what its moves are worth.
pub struct Shape<N, E> {
    graph: Graph<N, E>,
    scope: Scope,
    complete: Complete,
    /// The cost and the cover of each edge. The shapes that `stand_in` returns use the same ones.
    limits: Arc<Vec<(Cost, Cover)>>,
    layers: Layers,
    /// The cells of a table in which no layers share cells.
    layout: Layout,
    /// The demand of the root.
    demand: u16,
    /// The node whose row each node reads.
    owners: Vec<NodeId>,
    /// Every plan and table of this shape uses the same rows.
    rows: Arc<Rows<N>>,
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
    #[must_use]
    pub fn move_storage(self, storage: MoveStorage) -> Self {
        let shared_moves = match storage {
            MoveStorage::Own => None,
            MoveStorage::SharedShape => Some(self.move_list()),
        };
        Self {
            shared_moves,
            ..self
        }
    }

    /// With `Scope::FromRoot`, put the rows that expensive moves read first.
    fn sort_rows(self) -> Self {
        if let Scope::Everything(_) = self.scope {
            return self;
        }
        let shape = &self;
        let costs = |row: usize| {
            let node = shape.rows.nodes[row];
            let from = shape.rows.row_layers(node);
            let moves = shape.possible_moves(node, from);
            let outcomes = moves.flat_map(Outcomes::as_slice);
            outcomes.map(move |&outcome| {
                let packed = shape.pack(from, outcome, |_| ());
                (packed.child.row(), packed.cost)
            })
        };
        let reads = highest_costs(self.rows.nodes.len(), costs);
        let is_long = long_reads(&reads);
        let mut order: Vec<_> = (0..reads.len()).collect();
        order.sort_by_key(|&row| !is_long(row));
        let order = order.into_iter().map(|row| self.rows.nodes[row]);
        let node_layers = self.rows.node_layers();
        let rows = Rows::new(
            &self.graph.parts.node_map,
            &self.owners,
            &node_layers,
            order,
        );
        // The layers need the same number of rows as before.
        let rows = Arc::new(rows);
        Self { rows, ..self }
    }

    fn move_list(&self) -> Arc<MoveList<()>> {
        let moves = self.rows.nodes.iter().map(|&node| {
            let from = self.rows.row_layers(node);
            let pack = move |outcome: (_, _)| (self.pack(from, outcome, |_| ()), outcome.1);
            let moves = self.possible_moves(node, from);
            moves.map(move |outcomes| outcomes.map(pack))
        });
        Arc::new(MoveList::new(moves))
    }

    /// The memory of this shape, without `cost_and_cover_bytes`. With `MoveStorage::SharedShape`, this
    /// has the moves of all its tables. `Table::shared_bytes` is a part of it.
    pub fn bytes(&self) -> usize {
        let moves = self.shared_moves.as_ref().map_or(0, |moves| moves.bytes());
        vec_bytes(&self.owners) + self.rows.bytes() + self.layout.bytes() + moves
    }

    /// The memory of the costs and the covers. All shapes that `stand_in` makes from the same
    /// shape share it, so a solver that adds up several shapes counts it once.
    pub fn cost_and_cover_bytes(&self) -> usize {
        vec_bytes(&self.limits)
    }

    /// Where the tables have a node, or `None` if no walk in the scope reaches it. The place is valid
    /// for every table of this shape, so a search can find it once and then read many tables.
    pub fn place(&self, node: KnownNode) -> Option<Place> {
        self.rows.place(self.rows.node_map.id(node))
    }

    /// The memory of only the cells of a table with `Plan::share_budgets(amounts)`. A solver can use this
    /// to refuse a table before `earns`.
    pub fn cell_bytes<C: Encoding>(&self, amounts: NonZeroUsize) -> usize {
        let layout = self.layout.share(amounts);
        let cells = layout.group_cells().fold(0, usize::saturating_add);
        cells.saturating_mul(size_of::<C::Cell>())
    }

    /// The number of moves that a fill reads in one row for each amount of budget. A move with two
    /// outcomes counts twice.
    fn move_count_of(&self, node: NodeId) -> usize {
        let moves = self.possible_moves(node, self.rows.row_layers(node));
        moves.map(|outcomes| outcomes.as_slice().len()).sum()
    }

    /// At least the cell updates that fill a table up to `budget`. This includes the moves that `earns`
    /// drops with `MoveStorage::Own`.
    pub fn update_count(&self, budget: u16) -> u64 {
        let filled = self.layers.up_to(budget).min(self.layers.count);
        let rows = self.rows.nodes.iter().zip(&self.rows.last);
        let rows = rows.map(|(&node, &last)| (last, self.move_count_of(node)));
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
    #[must_use]
    pub fn stand_in(&self, stand_in: impl Fn(&N) -> N) -> Self {
        let has_all_demands = matches!(self.scope, Scope::Everything(_));
        assert!(
            has_all_demands,
            "a stand-in needs a recurrence over `all` nodes"
        );
        let shift = |node| self.rows.place(node).map(|place| place.layers.shift);
        let find = |node: NodeId| {
            let stand_in = self
                .graph
                .find(&stand_in(&self.graph.parts.nodes[node.0 as usize]));
            let stand_in = stand_in.map(|stand_in| {
                let NodeId(stand_in) = self.graph.parts.node_map.id(stand_in);
                self.owners[stand_in as usize]
            });
            // All nodes that share a row have the same shift.
            let stand_in = stand_in.filter(|&stand_in| shift(stand_in) == shift(node));
            stand_in.unwrap_or(node)
        };
        let owners: Vec<_> = self.owners.iter().map(|&owner| find(owner)).collect();
        for &NodeId(owner) in &owners {
            let is_last = owners[owner as usize] == NodeId(owner);
            assert!(is_last, "a stand-in has another node as its own stand-in");
        }
        // After a refund, a node can have more budget than its stand-in had before, and then the nodes
        // after the stand-in need more layers too.
        let layers = self.rows.places.iter().map(|place| {
            let place = place.expect("a recurrence over `all` nodes has every node");
            place.layers
        });
        let shifts: Vec<_> = layers.clone().map(|layers| layers.shift.into()).collect();
        let starts = layers.map(|layers| layers.last.into());
        let cost = |EdgeId(edge)| self.limits[edge as usize].0;
        let node_layers = layers_to_read(&self.graph, cost, &shifts, &owners, starts);
        self.with_owners(owners, &node_layers)
    }

    /// The same shape, but each node reads the row of its owner.
    fn with_owners(&self, owners: Vec<NodeId>, node_layers: &[Option<NodeLayers>]) -> Self {
        let order = self.rows.nodes.iter().copied();
        let rows = Rows::new(&self.graph.parts.node_map, &owners, node_layers, order);
        let shape = Self {
            layout: rows.layout(self.layout.layers.iter().map(|layer| layer.needed)),
            rows: Arc::new(rows),
            graph: self.graph.clone(),
            scope: self.scope,
            complete: self.complete,
            limits: Arc::clone(&self.limits),
            layers: self.layers,
            demand: self.demand,
            owners,
            shared_moves: None,
        };
        let shape = shape.sort_rows();
        match self.shared_moves {
            Some(_) => shape.move_storage(MoveStorage::SharedShape),
            None => shape,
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
        let edges = self.graph.parts.edges.iter();
        let weights: Vec<_> = edges.map(|edge| cells.weight(score(edge))).collect();
        let weight = |EdgeId(edge)| weights[edge as usize];
        let moves_of = |node| self.moves_of(node, self.rows.row_layers(node), weight);
        if cfg!(debug_assertions) {
            let nodes = (0..).map(NodeId).zip(&self.owners);
            let in_scope = nodes.filter_map(|(node, &owner)| {
                let place = self.rows.place(node)?;
                Some((node, owner, place.layers))
            });
            for (node, owner, layers) in in_scope {
                let better = moves_of(owner);
                for m in self.moves_of(node, layers, weight) {
                    let is_beaten = better
                        .iter()
                        .any(|other| other.beats(&m, self.complete, cells));
                    assert!(is_beaten, "a stand-in is worse than its node");
                }
            }
        }
        let possible = (self.rows.nodes.iter())
            .flat_map(|&node| self.possible_moves(node, self.rows.row_layers(node)))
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
            Some(list) => Moves::shared(list, weight),
            None => {
                let moves = self.rows.nodes.par_iter().map(|&node| {
                    let moves = moves_of(node);
                    without_beaten(&moves, self.complete, cells)
                });
                let moves: Vec<_> = moves.collect();
                Moves::Own(MoveList::new(moves.into_iter()))
            }
        };
        Ok(Plan {
            cells,
            complete: self.complete,
            moves: Arc::new(moves),
            rows: Arc::clone(&self.rows),
            layers: self.layers,
            layout: self.layout.clone(),
            most_demand: self.demand.into(),
            window: Arc::default(),
            task_cells: TASK_CELLS,
        })
    }

    /// The moves of a node that the last one of `layers` has the budget for.
    fn possible_moves(
        &self,
        node: NodeId,
        NodeLayers { shift, last }: NodeLayers,
    ) -> impl Iterator<Item = &Outcomes<(NodeId, EdgeId)>> + Clone {
        let most = i32::from(last - shift);
        self.graph
            .parts
            .moves
            .of(node)
            .iter()
            .filter(move |outcomes| {
                let mut edges = outcomes.as_slice().iter().map(|&(_, EdgeId(edge))| edge);
                edges.all(|edge| self.limits[edge as usize].0.needs <= most)
            })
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
        let moves = self.possible_moves(node, from);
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
        let spends = cost.spends + i32::from(from.shift) - i32::from(child.layers.shift);
        Packed {
            child: Child::new(self.rows.fill_row(child), cover.end == End::Allowed),
            cost: spends as u16,
            needs: cost.needs as u16 + from.shift,
            cover: cover.demand.clamp(0, self.demand.into()) as u16,
            weight: weight(EdgeId(edge)),
        }
    }
}

/// The class of each node and the number of classes. The nodes of a class have equal keys, and
/// `is_equal` holds for them.
pub(crate) fn split<I: Iterator<Item: Eq + Hash>>(
    nodes: usize,
    key: impl Fn(usize) -> I + Sync,
    is_equal: impl Fn(usize, usize) -> bool,
) -> (Vec<u32>, u32) {
    let hashes = (0..nodes).into_par_iter().map(|node| {
        let mut hasher = FxHasher::default();
        key(node).for_each(|part| part.hash(&mut hasher));
        hasher.finish()
    });
    let hashes: Vec<_> = hashes.collect();
    let mut found: Map<u64, (u32, usize)> = Map::default();
    let mut count = 0;
    let classes = hashes.into_iter().enumerate().map(|(node, mut hash)| {
        loop {
            let &mut (class, other) = found.entry(hash).or_insert((count, node));
            if other == node {
                count += 1;
                return class;
            }
            if key(node).eq(key(other)) && is_equal(node, other) {
                return class;
            }
            // Different keys can have the same hash.
            hash = hash.wrapping_add(1);
        }
    });
    (classes.collect(), count)
}

/// Split the classes of `split` until the moves of the nodes of a class lead to nodes of the same
/// classes. `children` has the nodes that the moves of a node lead to.
pub(crate) fn split_by_children<I: Iterator<Item = NodeId>>(
    (mut classes, mut count): (Vec<u32>, u32),
    children: impl Fn(usize) -> I + Sync,
) -> (Vec<u32>, u32) {
    loop {
        let key = |node| {
            let children = children(node).map(|NodeId(to)| classes[to as usize]);
            once(classes[node]).chain(children)
        };
        let (next, next_count) = split(classes.len(), key, |_, _| true);
        let is_stable = next_count == count;
        (classes, count) = (next, next_count);
        if is_stable {
            return (classes, count);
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
) -> Vec<usize> {
    let none = || vec![0; rows];
    // Each part has costs for all rows.
    let parts = (0..rows).into_par_iter().with_min_len(1 << 12);
    let parts = parts.fold(none, |mut costs, from| {
        for (row, cost) in reads(from) {
            let highest = &mut costs[row as usize];
            *highest = usize::from(cost).max(*highest);
        }
        costs
    });
    parts.reduce(none, |mut costs, others| {
        for (cost, other) in costs.iter_mut().zip(others) {
            *cost = other.max(*cost);
        }
        costs
    })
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
