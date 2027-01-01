//! From a plan to the values.
use crate::{
    AtomicFlag, BuildError, Complete, Encoding, Interrupted, NoWalk, Node, OneScore, Outcomes,
    Points, Position, Walk, X8,
    buffers::{Buffers, Window},
    fill::Moves,
    graph::{KnownNode, NodeId, NodeMap, unique_number},
    layout::{Layer, Layout, Strip},
    memory::{Buffer, MemoryBudget, OutOfMemory, Reservation, vec_bytes},
    stages::{Layers, Move, Packed, highest_costs},
};
use rayon::prelude::*;
use std::{
    cmp::Reverse,
    num::NonZeroUsize,
    ops::Range,
    sync::{Arc, OnceLock},
};

/// What a table will take, before it has any memory.
#[derive(Clone, Copy, Debug)]
pub struct Estimate {
    pub cells: usize,
    /// The table after the fill, without `shared_bytes`.
    pub own_bytes: usize,
    /// The parts that other tables of the same `Shape` also use.
    pub shared_bytes: usize,
    /// Everything during the fill: cells, moves, buffers and the shared parts.
    pub peak_bytes: usize,
    /// What `Plan::reserve` allocates.
    pub reserve_bytes: usize,
    /// The cells of each row times its moves.
    pub updates: u64,
    /// The most budget that a lookup adds because layers share cells.
    pub budget_rounding: usize,
}

/// Where a node is in every table of one `Shape`. Reading a table with it does not hash the node.
///
/// The place of another shape could give a bound that is too low. In a debug build, every lookup checks
/// the shape.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    pub(crate) index: u32,
    /// See `Rows::shape`.
    shape: u32,
    pub(crate) layers: NodeLayers,
}

/// The layers of a node.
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

/// The rows of a shape. All of its plans and tables use this.
pub(crate) struct Rows<N> {
    pub node_map: Arc<NodeMap<N>>,
    /// Where each node is, or `None` if no walk in the scope reaches it.
    pub places: Buffer<Option<Place>>,
    /// The node whose moves each row has, in the order in which the rows are filled.
    pub nodes: Buffer<NodeId>,
    /// The highest layer that a node of each row needs.
    pub last: Buffer<u16>,
    /// The rows in the order in which the cells are stored, in descending order of `last`. The rows that
    /// a layer needs then come first.
    pub stored: Buffer<u32>,
    /// A different number for every shape. Lookups compare it with `Place::shape`.
    shape: u32,
}

impl<N: Node> Rows<N> {
    /// Each node reads the row of its owner, which has the same shift. The rows are filled in this
    /// `order` of their nodes.
    pub fn new(
        memory: &MemoryBudget,
        node_map: &Arc<NodeMap<N>>,
        owners: &[NodeId],
        node_layers: &[Option<NodeLayers>],
        order: impl Iterator<Item = NodeId> + Clone,
    ) -> Result<Self, OutOfMemory> {
        let has_row = |&node: &NodeId| {
            let id = node.0 as usize;
            owners[id] == node && node_layers[id].is_some()
        };
        let order = order.filter(has_row);
        let mut nodes = memory.buffer(order.clone().count())?;
        order.for_each(|node| nodes.push(node));
        let mut own = memory.zeroed::<usize>(owners.len())?;
        for (row, &NodeId(node)) in nodes.iter().enumerate() {
            own[node as usize] = row;
        }
        let row = |&NodeId(owner): &NodeId| own[owner as usize];
        let mut last = memory.zeroed::<u16>(nodes.len())?;
        for (owner, layers) in owners.iter().zip(node_layers) {
            if let Some(layers) = layers {
                let last = &mut last[row(owner)];
                *last = layers.last.max(*last);
            }
        }
        let mut stored = memory.collect(0..nodes.len() as u32)?;
        // The sort copies up to all of the rows.
        let sorting = memory.reserve(stored.bytes())?;
        stored.sort_by_key(|&row| Reverse(last[row as usize]));
        drop(sorting);
        let mut indices = memory.zeroed(nodes.len())?;
        for (index, &row) in (0..).zip(stored.iter()) {
            indices[row as usize] = index;
        }
        let shape = unique_number();
        let places = owners.iter().zip(node_layers).map(|(owner, &layers)| {
            Some(Place {
                layers: layers?,
                index: indices[row(owner)],
                shape,
            })
        });
        Ok(Self {
            node_map: Arc::clone(node_map),
            places: memory.collect(places)?,
            nodes,
            last,
            stored,
            shape,
        })
    }

    pub fn bytes(&self) -> usize {
        let Self {
            node_map: _,
            places,
            nodes,
            last,
            stored,
            shape: _,
        } = self;
        let lists = places.bytes() + nodes.bytes() + last.bytes() + stored.bytes();
        // The rows are in an `Arc`, so they have an allocation of their own.
        size_of::<Self>() + lists
    }

    /// The cells of a table whose layers need these demands and share no cells.
    pub fn layout(&self, strips: impl Iterator<Item = Strip>) -> Layout {
        let layers = strips.enumerate().map(|(t, strip)| {
            let needs_layer = |&row: &u32| usize::from(self.last[row as usize]) >= t;
            (strip, self.stored.partition_point(needs_layer))
        });
        Layout::new(layers, NonZeroUsize::MIN)
    }

    /// Whether the rows are stored in the order in which they are filled.
    pub fn stored_as_filled(&self) -> bool {
        self.stored.is_sorted()
    }

    pub fn place(&self, NodeId(node): NodeId) -> Option<Place> {
        self.places[node as usize]
    }

    /// The row of a place in the order in which the rows are filled.
    pub fn fill_row(&self, place: Place) -> u32 {
        self.stored[place.index as usize]
    }

    /// The layers of the row that a node reads. The node needs only a part of them if another node
    /// of the row has more budget.
    pub fn row_layers(&self, node: NodeId) -> NodeLayers {
        let place = self.place(node).expect("the scope has the node");
        NodeLayers {
            last: self.last[self.fill_row(place) as usize],
            ..place.layers
        }
    }

    /// `place` for a caller that does not have a `NodeId`.
    pub fn find(&self, node: &N) -> Option<Place> {
        self.place(self.node_map.id(self.node_map.find(node)?))
    }
}

/// A table that is not filled. A plan is cheap to clone, so a solver can keep several.
pub struct Plan<N, C: Encoding> {
    pub(crate) cells: C,
    pub(crate) complete: Complete,
    pub(crate) moves: Arc<Moves<C::Weight>>,
    pub(crate) rows: Arc<Rows<N>>,
    pub(crate) layers: Layers,
    pub(crate) layout: Layout,
    /// The demand of the root.
    pub(crate) most_demand: usize,
    /// See `Plan::window`. It does not depend on `layout`, so the clones of a plan share it.
    pub(crate) window: Arc<OnceLock<Window>>,
    /// See `Plan::task_cells`.
    pub(crate) task_cells: usize,
    /// The memory of the graph. It does not count `layout`, which has a few numbers for each amount of
    /// budget, or what `window` uses for a moment, which is 2 bytes for each row.
    pub(crate) memory: MemoryBudget,
}

// `derive` would ask for `N: Clone`.
impl<N, C: Encoding> Clone for Plan<N, C> {
    fn clone(&self) -> Self {
        Self {
            cells: self.cells,
            complete: self.complete,
            moves: Arc::clone(&self.moves),
            rows: Arc::clone(&self.rows),
            layers: self.layers,
            layout: self.layout.clone(),
            most_demand: self.most_demand,
            window: Arc::clone(&self.window),
            task_cells: self.task_cells,
            memory: self.memory.clone(),
        }
    }
}

impl<N: Node, C: Encoding> Plan<N, C> {
    /// Lever, precision. Groups of `amounts` neighbouring amounts of budget store the best of their
    /// bounds. With 1, no amounts share cells.
    #[must_use]
    pub fn share_budgets(self, amounts: NonZeroUsize) -> Self {
        let layout = self.layout.share(amounts);
        Self { layout, ..self }
    }

    /// Lever, speed only. The fewest cells that a thread fills.
    #[must_use]
    pub fn task_cells(self, task_cells: usize) -> Self {
        Self { task_cells, ..self }
    }

    /// The fewest rows of `width` cells that a thread fills.
    pub(crate) fn rows_per_task(&self, width: usize) -> usize {
        self.task_cells.div_ceil(width)
    }

    pub fn estimate(&self) -> Estimate {
        let size = size_of::<C::Cell>();
        let cells = self.layout.group_cells().fold(0, usize::saturating_add);
        let headers = self.layout.group_count(self.layers.count) * size_of::<Buffer<C::Cell>>();
        let own_bytes = (cells.saturating_mul(size)).saturating_add(headers + self.layout.bytes());
        let shared_bytes = self.rows.bytes();
        let buffers = if self.needs_buffers() {
            let cells = self.window().cells(&self.layout).into_iter().flatten();
            cells.fold(0, usize::saturating_add).saturating_mul(size)
        } else {
            0
        };
        let reserve_bytes = own_bytes.saturating_add(buffers);
        Estimate {
            cells,
            own_bytes,
            shared_bytes,
            peak_bytes: reserve_bytes.saturating_add(self.moves.bytes() + shared_bytes),
            reserve_bytes,
            updates: self.updates(self.layers.count),
            budget_rounding: self.layout.shared.get() - 1,
        }
    }

    /// The updates of the first `count` layers, as in `Estimate::updates`.
    fn updates(&self, count: usize) -> u64 {
        let rows = self.rows.last.iter().enumerate();
        let rows = rows.map(|(row, &last)| (last, self.moves.count_of(row)));
        self.layout.updates(count, rows)
    }

    /// Allocate everything that the fill needs. After this only the flag can end the fill, so the
    /// solver can drop the graph and the other plans.
    pub fn reserve(&self) -> Result<Reserved<N, C>, OutOfMemory> {
        let mut buffers = self.empty_buffers();
        if let Some(buffers) = &mut buffers {
            buffers.reserve(&self.memory, &self.layout)?;
        }
        let groups = self.new_groups(0..self.layout.group_count(self.layers.count))?;
        let mut table = self.empty_table()?;
        table.groups.try_reserve_exact(groups.len())?;
        Ok(Reserved {
            table,
            groups,
            buffers,
            plan: self.clone(),
        })
    }

    /// A table that grows with the budget and keeps its moves.
    ///
    /// # Panics
    ///
    /// Panics if amounts of budget share cells, because the crate cannot find a walk then.
    pub fn into_growing(self) -> Result<Growing<N, C>, OutOfMemory> {
        assert!(!self.layout.is_shared(), "amounts of budget share cells");
        Ok(Growing {
            table: self.empty_table()?,
            buffers: self.empty_buffers(),
            plan: self,
        })
    }

    fn empty_table(&self) -> Result<Table<N, C>, OutOfMemory> {
        let groups = self.layout.group_count(self.layers.count) * size_of::<Buffer<C::Cell>>();
        Ok(Table {
            _counted: self.memory.reserve(self.layout.bytes() + groups)?,
            cells: self.cells,
            rows: Arc::clone(&self.rows),
            layout: self.layout.clone(),
            most_demand: self.most_demand,
            groups: Vec::new(),
            filled: 0,
        })
    }

    fn empty_buffers(&self) -> Option<Buffers<C::Cell>> {
        (self.needs_buffers()).then(|| Buffers::new(self.window()))
    }

    /// Whether the table does not store the earlier layers as the fill reads them.
    fn needs_buffers(&self) -> bool {
        self.layout.is_shared() || !self.rows.stored_as_filled()
    }

    /// Which rows of the earlier layers the buffers have.
    pub(crate) fn window(&self) -> Window {
        *self.window.get_or_init(|| self.compute_window())
    }

    fn compute_window(&self) -> Window {
        let rows = self.rows.nodes.len();
        let reads = |row| {
            let outcomes = self.moves.with_edges(row).flat_map(|outcomes| {
                let (first, second) = match outcomes {
                    Outcomes::Single(outcome) => (outcome, None),
                    Outcomes::Worst([a, b]) => (a, Some(b)),
                };
                std::iter::once(first).chain(second)
            });
            outcomes.map(|(packed, _)| (packed.child.row(), packed.cost))
        };
        Window::new(highest_costs(rows, reads))
    }

    /// The memory for the cells of these groups of layers.
    fn new_groups(&self, groups: Range<usize>) -> Result<Vec<Buffer<C::Cell>>, OutOfMemory> {
        let cells = self.layout.group_cells();
        // The operating system zeroes new memory when a thread first writes to it, so the threads
        // that fill the rows share that work. In WebAssembly the allocator would write the zeros.
        let group = |cells: usize| {
            if cfg!(not(target_family = "wasm")) {
                self.memory.zeroed(cells)
            } else {
                self.memory.buffer(cells)
            }
        };
        cells
            .take(groups.end)
            .skip(groups.start)
            .map(group)
            .collect()
    }

    pub fn node_map(&self) -> &NodeMap<N> {
        &self.rows.node_map
    }

    /// The value of a cell to which no move leads.
    pub(crate) fn nothing(&self) -> C::Cell {
        match self.complete {
            Complete::Whenever => self.cells.complete(),
            Complete::WithLeftovers | Complete::Exactly => self.cells.no_walk(),
        }
    }

    /// The best value of a walk that begins with `m`. `read` gets a layer, a row and a column.
    pub(crate) fn value(
        &self,
        read: impl Fn(usize, usize, usize) -> C::Cell,
        m: &Move<C::Weight>,
        layer: usize,
        demand: usize,
    ) -> C::Cell {
        match m.map(|(packed, _)| self.outcome_value(&read, packed, layer, demand)) {
            Outcomes::Single(value) => value,
            Outcomes::Worst([a, b]) => self.cells.worse(a, b),
        }
    }

    fn outcome_value(
        &self,
        read: impl Fn(usize, usize, usize) -> C::Cell,
        packed: Packed<C::Weight>,
        layer: usize,
        demand: usize,
    ) -> C::Cell {
        if usize::from(packed.needs) > layer {
            return self.cells.no_walk();
        }
        let left = layer - usize::from(packed.cost);
        let missing = demand.saturating_sub(packed.cover.into());
        let mut after = read(left, packed.child.row() as usize, missing);
        if self.can_end(packed, left, missing) {
            after = self.cells.better(after, self.cells.complete());
        }
        self.cells.earn(after, packed.weight)
    }

    /// Whether a walk can end with a move after which this demand is left and that leads to layer
    /// `left`. `Complete::Exactly` has no refunds, so its layers are the budgets.
    fn can_end(&self, packed: Packed<C::Weight>, left: usize, missing: usize) -> bool {
        match self.complete {
            Complete::WithLeftovers => packed.child.ends() && missing == 0,
            Complete::Exactly => packed.child.ends() && missing == 0 && left == 0,
            Complete::Whenever => true,
        }
    }
}

/// The memory of a table and what the fill reads.
pub struct Reserved<N, C: Encoding> {
    plan: Plan<N, C>,
    table: Table<N, C>,
    /// Empty, with the memory for the cells.
    groups: Vec<Buffer<C::Cell>>,
    pub(crate) buffers: Option<Buffers<C::Cell>>,
}

impl<N: Node, C: Encoding> Reserved<N, C> {
    /// The table does not keep the moves.
    pub fn fill(self, stop: &AtomicFlag) -> Result<Table<N, C>, Interrupted> {
        let Self {
            plan,
            mut table,
            groups,
            mut buffers,
        } = self;
        table.fill(&plan, plan.layers.count, groups, buffers.as_mut(), stop)?;
        Ok(table)
    }
}

/// The bounds. These rules apply to every lookup, in this order:
///
/// 1. A position with a budget below 0 has no walk.
/// 2. If the table does not have the node, or does not have it with this budget, the bound is unknown.
/// 3. A demand below 0 counts as 0, and one above the demand of the root counts as the demand of the
///    root. A walk that covers more also covers less, so this bound is never too low.
/// 4. If the table does not have the demand with this budget, the bound is unknown if the demand is
///    lower than the ones it has. If the demand is higher, the position has no walk.
pub struct Table<N, C: Encoding> {
    cells: C,
    rows: Arc<Rows<N>>,
    layout: Layout,
    pub(crate) most_demand: usize,
    /// The cells of each group of layers. Each group has its own allocation, so freeing the last ones
    /// does not move the others.
    groups: Vec<Buffer<C::Cell>>,
    /// The number of layers that are filled.
    filled: usize,
    /// The memory of `layout` and of the list of the groups.
    _counted: Reservation,
}

/// What a table says about the complete walks from a position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bound<A> {
    /// No complete walk earns more.
    AtMost(A),
    /// There is no complete walk. This is a proof.
    NoWalk,
    /// The table does not have the position, so anything is possible.
    Unknown,
}

impl<N: Node, C: Encoding> Table<N, C> {
    /// The bound of one position, for tests, setup and debugging.
    pub fn bound(&self, position: Position<N>) -> Bound<C::Score> {
        let Position {
            node,
            budget,
            demand,
        } = position;
        let Ok(budget) = usize::try_from(budget) else {
            return Bound::NoWalk;
        };
        let Some(place) = self.rows.find(&node) else {
            return Bound::Unknown;
        };
        let Some(cell) = self.cell_at(place, budget, demand) else {
            return Bound::Unknown;
        };
        (self.cells.score(cell)).map_or(Bound::NoWalk, Bound::AtMost)
    }

    #[inline]
    fn cell_at(&self, place: Place, budget: usize, demand: i32) -> Option<C::Cell> {
        let layer = place.layers.layer(budget)?;
        self.assert_filled(layer, budget);
        let demand = usize::try_from(demand).unwrap_or(0).min(self.most_demand);
        self.cell(layer, place.index, demand)
    }

    /// See `NodeMap::find`.
    pub fn find(&self, node: &N) -> Option<KnownNode> {
        self.rows.node_map.find(node)
    }

    pub fn node_map(&self) -> &NodeMap<N> {
        &self.rows.node_map
    }

    /// The same as `Shape::place`, for a solver that has dropped the shape.
    pub fn place(&self, node: KnownNode) -> Option<Place> {
        self.rows.place(self.rows.node_map.id(node))
    }

    /// `bound` for the inner loop of a search, as a plain number: `no_walk` if there is no complete
    /// walk, and the score of `Encoding::most` if the bound is unknown.
    #[inline]
    pub fn bound_at(&self, position: Position<Place>, no_walk: C::Score) -> C::Score {
        let Position {
            node: place,
            budget,
            demand,
        } = position;
        debug_assert_eq!(
            place.shape, self.rows.shape,
            "the place is from another shape"
        );
        let Ok(budget) = usize::try_from(budget) else {
            return no_walk;
        };
        let cell = self
            .cell_at(place, budget, demand)
            .unwrap_or_else(|| self.cells.most());
        self.cells.score(cell).unwrap_or(no_walk)
    }

    /// Read eight independently addressed positions with the same conventions as [Self::bound_at].
    #[inline]
    pub fn upper8(
        &self,
        places: [Place; 8],
        budgets: X8,
        demands: X8,
        no_walk: C::Score,
    ) -> [C::Score; 8] {
        std::array::from_fn(|i| {
            let position = Position {
                node: places[i],
                budget: budgets[i],
                demand: demands[i],
            };
            self.bound_at(position, no_walk)
        })
    }

    /// The positions with one node and one budget, for a search that reads several of them together.
    ///
    /// # Panics
    ///
    /// Panics if a `Growing` table does not have this budget yet, and in a debug build if `place` is
    /// from another shape.
    #[inline(always)]
    pub fn row(&self, place: Place, budget: i32) -> Bounds<'_, C> {
        let is_same = place.shape == self.rows.shape;
        debug_assert!(is_same, "the place is from another shape");
        let empty = |above| Bounds {
            cells: self.cells,
            most_demand: self.most_demand,
            first: 0,
            row: &[],
            above,
        };
        let Ok(budget) = usize::try_from(budget) else {
            return empty(self.cells.no_walk());
        };
        let Some(layer) = place.layers.layer(budget) else {
            return empty(self.cells.most());
        };
        self.assert_filled(layer, budget);
        let Layer {
            needed,
            group,
            stored,
            ..
        } = self.layout.layers[layer];
        let first = place.index as usize * stored.width() + needed.lo() - stored.lo();
        Bounds {
            first: needed.lo(),
            row: &self.groups[group][first..][..needed.width()],
            ..empty(self.cells.no_walk())
        }
    }

    /// The memory that is freed if this table is dropped.
    pub fn own_bytes(&self) -> usize {
        self.layout.bytes()
            + vec_bytes(&self.groups)
            + self.groups.iter().map(Buffer::bytes).sum::<usize>()
    }

    /// The memory that this table shares with the other tables of its `Shape`, without the `NodeMap`,
    /// which the tables of all shapes share. A solver that adds up several tables counts it once, or
    /// not at all if it counts `Shape::bytes`.
    pub fn shared_bytes(&self) -> usize {
        self.rows.bytes()
    }

    /// `index` is `Place::index`. Return `None` if the layer leaves out the demand.
    pub(crate) fn cell(&self, layer: usize, index: u32, demand: usize) -> Option<C::Cell> {
        let Layer {
            needed,
            group,
            stored,
            ..
        } = self.layout.layers[layer];
        // Another layer of the group can store a value outside of `needed` that is too low for this
        // one.
        Some(if demand.checked_sub(needed.lo())? < needed.width() {
            self.groups[group][index as usize * stored.width() + demand - stored.lo()]
        } else {
            self.cells.no_walk()
        })
    }

    /// Fill the first `count` layers. `groups` has the memory for each new group of layers. After an
    /// error, the layers that are finished stay.
    fn fill(
        &mut self,
        plan: &Plan<N, C>,
        count: usize,
        groups: Vec<Buffer<C::Cell>>,
        mut buffers: Option<&mut Buffers<C::Cell>>,
        stop: &AtomicFlag,
    ) -> Result<(), Interrupted> {
        let mut groups = groups.into_iter();
        let mut next_group = || groups.next().expect("each new group has memory");
        for t in self.filled..count {
            if stop.is_set() {
                return Err(Interrupted);
            }
            let Layer { rows, group, .. } = self.layout.layers[t];
            if let Some(buffers) = &mut buffers {
                let mut layer = buffers.next();
                plan.fill_layer(t, self.rows.nodes.len(), buffers.layers(), &mut layer);
                if group == self.groups.len() {
                    let mut cells = next_group();
                    // `new_groups` returns either all cells or none.
                    if cells.is_empty() {
                        let size = self.layout.group_cells().nth(group);
                        let size = size.expect("every layer has a group");
                        // Use all threads, because this is the first write to the memory.
                        cells.par_extend(rayon::iter::repeat_n(plan.nothing(), size));
                    }
                    self.groups.push(cells);
                    self.store_first(t, &layer, plan);
                } else {
                    self.raise(t, &layer, plan);
                }
                buffers.push(layer, t, &self.layout);
            } else {
                let mut layer = next_group();
                plan.fill_layer(t, rows, self.groups.iter().rev(), &mut layer);
                self.groups.push(layer);
            }
            self.filled += 1;
        }
        // No later layer reads the buffers.
        if count == self.layout.layers.len()
            && let Some(buffers) = buffers
        {
            buffers.clear();
        }
        Ok(())
    }

    /// Set all cells of the group of layer `t`, which is the first layer of the group. `layer` has all
    /// rows in the order in which they are filled.
    fn store_first(&mut self, t: usize, layer: &[C::Cell], plan: &Plan<N, C>) {
        let Layer {
            needed,
            rows,
            group,
            stored,
        } = self.layout.layers[t];
        let width = needed.width();
        let start = needed.lo() - stored.lo();
        let stored_rows = &self.rows.stored[..rows];
        (self.groups[group].par_chunks_exact_mut(stored.width()))
            .enumerate()
            .with_min_len(plan.rows_per_task(stored.width()))
            .for_each(|(i, cells)| {
                let Some(&row) = stored_rows.get(i) else {
                    cells.fill(plan.nothing());
                    return;
                };
                cells[..start].fill(plan.nothing());
                cells[start..][..width].copy_from_slice(&layer[row as usize * width..][..width]);
                cells[start + width..].fill(plan.nothing());
            });
    }

    /// Raise the cells of layer `t` to the values in `layer`, which has all rows in the order in which
    /// they are filled.
    fn raise(&mut self, t: usize, layer: &[C::Cell], plan: &Plan<N, C>) {
        let Layer {
            needed,
            rows,
            group,
            stored,
        } = self.layout.layers[t];
        let width = needed.width();
        (self.groups[group].par_chunks_exact_mut(stored.width()))
            .zip(&self.rows.stored[..rows])
            .with_min_len(plan.rows_per_task(width))
            .for_each(|(cells, &row)| {
                let cells = &mut cells[needed.lo() - stored.lo()..][..width];
                let values = &layer[row as usize * width..][..width];
                for (cell, &value) in cells.iter_mut().zip(values) {
                    *cell = self.cells.better(*cell, value);
                }
            });
    }

    fn assert_filled(&self, layer: usize, budget: usize) {
        let is_filled = layer < self.filled;
        assert!(is_filled, "the table is not filled up to budget {budget}");
    }
}

/// The bounds of the positions with one node and one budget, see `Table::bounds`.
#[derive(Clone, Copy)]
pub struct Bounds<'a, C: Encoding> {
    pub(crate) cells: C,
    /// The demand of the root.
    pub(crate) most_demand: usize,
    /// The demand of the first cell in `row`.
    pub(crate) first: usize,
    pub(crate) row: &'a [C::Cell],
    /// The cell of a higher demand than those of `row`: `Encoding::no_walk`, or `Encoding::most` if
    /// the table does not have the node with this budget.
    pub(crate) above: C::Cell,
}

impl<C: Encoding> Bounds<'_, C> {
    #[inline]
    pub fn bound(&self, demand: i32, no_walk: C::Score) -> C::Score {
        let demand = usize::try_from(demand).unwrap_or(0).min(self.most_demand);
        let cell = match demand.checked_sub(self.first) {
            Some(i) => self.row.get(i).copied().unwrap_or(self.above),
            None => self.cells.most(),
        };
        self.cells.score(cell).unwrap_or(no_walk)
    }

    /// Read eight demands in this row. Unknown lanes return the largest bound.
    #[inline]
    pub fn upper8(&self, demand: X8, no_walk: C::Score) -> [C::Score; 8] {
        demand.map(|demand| self.bound(demand, no_walk))
    }
}

impl Bounds<'_, Points> {
    /// [Self::upper8] for the inner loop of a search that reads many tables with the same demands. Each
    /// demand must be from 0 to the one of the root. If there is no complete walk, the value is
    /// some number below half of `Points::no_walk`, which is negative.
    #[inline]
    pub fn cells_x8(&self, demand: X8) -> X8 {
        demand.map(|demand| {
            let demand = demand as usize;
            debug_assert!(demand <= self.most_demand, "the demand is out of range");
            demand.checked_sub(self.first).map_or(Points.most(), |i| {
                self.row.get(i).copied().unwrap_or(self.above)
            })
        })
    }
}

/// A table that keeps its moves. `table` has the bounds so far.
pub struct Growing<N, C: Encoding> {
    plan: Plan<N, C>,
    table: Table<N, C>,
    pub(crate) buffers: Option<Buffers<C::Cell>>,
}

impl<N: Node, C: Encoding> Growing<N, C> {
    /// Fill the table up to `budget`. With `from_root`, this is the budget of the root. After an
    /// error, the budgets that are filled stay.
    ///
    /// # Panics
    ///
    /// Panics if `budget` is above the one of the recurrence.
    pub fn extend_to(&mut self, budget: u16, stop: &AtomicFlag) -> Result<(), BuildError> {
        let layers = self.plan.layers.up_to(budget);
        let most = self.plan.layers.count;
        assert!(layers <= most, "budget {budget} is above the scope");
        if layers <= self.table.filled {
            return Ok(());
        }
        if let Some(buffers) = &mut self.buffers {
            buffers.reserve(&self.plan.memory, &self.plan.layout)?;
        }
        let groups = self.table.groups.len()..self.plan.layout.group_count(layers);
        let groups = self.plan.new_groups(groups)?;
        let buffers = self.buffers.as_mut();
        self.table.fill(&self.plan, layers, groups, buffers, stop)?;
        Ok(())
    }

    /// Free the memory of every budget above `budget`. This can also free the budgets up to it, if the
    /// table does not store them as the fill reads them. `extend_to` fills them again.
    pub fn shorten_to(&mut self, budget: u16) {
        let layers = self.plan.layers.up_to(budget);
        if layers >= self.table.filled {
            return;
        }
        let layers = match &mut self.buffers {
            // The buffers do not have the last layers before `layers`.
            Some(buffers) => {
                buffers.clear();
                0
            }
            None => layers,
        };
        self.table.groups.truncate(layers);
        self.table.filled = layers;
    }

    pub fn table(&self) -> &Table<N, C> {
        &self.table
    }

    /// Read a row of the filled part of the table. See [Table::row].
    #[inline]
    pub fn row(&self, place: Place, budget: i32) -> Bounds<'_, C> {
        self.table.row(place, budget)
    }

    /// The updates of the budgets that are filled, as in `Estimate::updates`.
    pub fn update_count(&self) -> u64 {
        self.plan.updates(self.table.filled)
    }

    /// The number of cells that are filled.
    pub fn filled_cells(&self) -> usize {
        self.table.groups.iter().map(|group| group.len()).sum()
    }

    /// The memory of the cells and the moves, without the parts that other tables also use.
    pub fn own_bytes(&self) -> usize {
        self.table.own_bytes()
            + self.plan.moves.own_bytes()
            + self.plan.layout.bytes()
            + self.buffers.as_ref().map_or(0, Buffers::bytes)
    }

    /// A complete walk that earns the bound of `from`. If ending it is worth as much as going on, it
    /// ends.
    ///
    /// If several moves have the best value, the walk takes the first one in the order of the
    /// graph, with all moves of one outcome before those of two. See `Graph::explore`.
    ///
    /// # Panics
    ///
    /// Panics if the bound is unknown, because `NoWalk` is a proof, and if the demand is above the one
    /// of the root. Panics with `from_root` if the walk reads a demand that the table leaves out.
    /// No walk from the root does.
    pub fn best_walk(&self, from: Position<N>) -> Result<Walk, NoWalk>
    where
        C: OneScore,
    {
        let Self {
            plan,
            table,
            buffers: _,
        } = self;
        let Position {
            node,
            budget,
            demand,
        } = from;
        match table.bound(from) {
            Bound::AtMost(_) => {}
            Bound::NoWalk => return Err(NoWalk(())),
            Bound::Unknown => panic!("the table does not have the node with budget {budget}"),
        }
        let most = plan.most_demand;
        assert!(
            demand <= most as i32,
            "the demand is above the one of the root"
        );
        let place = table.rows.find(&node).expect("the bound is known");
        let mut row = table.rows.fill_row(place) as usize;
        let layer = place.layers.layer(budget as usize);
        let mut layer = layer.expect("the bound is known");
        let mut demand = demand.max(0) as usize;
        let complete = plan.cells.complete();
        let cell = |layer, row: usize, demand| {
            let place = table.rows.place(table.rows.nodes[row]);
            let place = place.expect("a node with a row has a place");
            let cell = table.cell(layer, place.index, demand);
            cell.expect("the table has every demand that the walk reads")
        };
        let mut walk = Vec::new();
        loop {
            let best = cell(layer, row, demand);
            if plan.complete == Complete::Whenever && best == complete {
                return Ok(Walk::new(walk, &self.plan.rows.node_map));
            }
            let m = (plan.moves.with_edges(row))
                .find(|m| plan.value(cell, m, layer, demand) == best)
                .expect("a move has the value of the cell");
            let (packed, edge) = match m {
                Outcomes::Single(outcome) => outcome,
                Outcomes::Worst([a, b]) => {
                    let value = plan.outcome_value(cell, a.0, layer, demand);
                    if value == best { a } else { b }
                }
            };
            walk.push(edge);
            layer -= usize::from(packed.cost);
            demand = demand.saturating_sub(packed.cover.into());
            row = packed.child.row() as usize;
            let next = cell(layer, row, demand);
            if plan.can_end(packed, layer, demand) && plan.cells.better(next, complete) == complete
            {
                return Ok(Walk::new(walk, &self.plan.rows.node_map));
            }
        }
    }
}
