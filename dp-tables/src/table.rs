//! The values of a table: reserve the memory, fill it and read it.
use crate::{
    AtomicFlag, BuildError, Complete, Encoding, Interrupted, NoWalk, Node, OneScore, Outcomes,
    Place, Plan, Points, Position, Walk, X8,
    buffers::Buffers,
    graph::{KnownNode, NodeMap},
    layout::{Layer, Layout},
    memory::{Buffer, OutOfMemory},
    plan::FirstWrite,
    rows::Rows,
};
use rayon::prelude::*;
use std::{ops::Range, sync::Arc};

impl<N: Node, C: Encoding> Plan<N, C> {
    /// Allocate everything that the fill needs. After this only the flag can end the fill, so the
    /// solver can drop the graph and the other plans.
    pub fn reserve(&self) -> Result<Reserved<N, C>, OutOfMemory> {
        let mut buffers = self.empty_buffers();
        if let Some(buffers) = &mut buffers {
            buffers.reserve(&self.memory, &self.layout)?;
        }
        let groups = self.new_groups(0..self.layout.group_count(self.layers.count))?;
        Ok(Reserved {
            table: self.empty_table()?,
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
        let groups = self.layout.group_count(self.layers.count);
        Ok(Table {
            cells: self.cells,
            rows: Arc::clone(&self.rows),
            layout: Arc::clone(&self.layout),
            most_demand: self.most_demand,
            groups: self.memory.buffer(groups)?,
            filled: 0,
        })
    }

    fn empty_buffers(&self) -> Option<Buffers<C::Cell>> {
        (self.needs_buffers()).then(|| Buffers::new(self.window()))
    }

    /// The memory for the cells of these groups of layers.
    fn new_groups(&self, groups: Range<usize>) -> Result<Vec<Buffer<C::Cell>>, OutOfMemory> {
        let cells = self.layout.group_cells();
        let group = |cells: usize| match self.first_write {
            FirstWrite::System => self.memory.zeroed(cells),
            FirstWrite::Fill => self.memory.buffer(cells),
        };
        cells
            .take(groups.end)
            .skip(groups.start)
            .map(group)
            .collect()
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
    layout: Arc<Layout>,
    pub(crate) most_demand: usize,
    /// The cells of each group of layers. Each group has its own allocation, so freeing the last ones
    /// does not move the others.
    groups: Buffer<Buffer<C::Cell>>,
    filled: usize,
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
        self.groups.bytes() + self.groups.iter().map(Buffer::bytes).sum::<usize>()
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
            let layer = self.layout.layers[t];
            if let Some(buffers) = &mut buffers {
                let mut values = buffers.next();
                plan.fill_layer(t, self.rows.nodes.len(), buffers.layers(), &mut values);
                if layer.group == self.groups.len() {
                    let mut cells = next_group();
                    // `new_groups` returns either all cells or none.
                    if cells.is_empty() {
                        // Use all threads, because this is the first write to the memory.
                        let nothing = rayon::iter::repeat_n(plan.nothing(), layer.group_cells());
                        cells.par_extend(nothing);
                    }
                    self.groups.push(cells);
                    self.store_first(t, &values, plan);
                } else {
                    self.raise(t, &values, plan);
                }
                buffers.push(values, t, &self.layout);
            } else {
                let mut cells = next_group();
                plan.fill_layer(t, layer.rows, self.groups.iter().rev(), &mut cells);
                self.groups.push(cells);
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

/// The bounds of the positions with one node and one budget, see `Table::row`.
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

    pub fn filled_cells(&self) -> usize {
        self.table.groups.iter().map(|group| group.len()).sum()
    }

    /// The memory of the cells and the moves, without the parts that other tables also use.
    pub fn own_bytes(&self) -> usize {
        self.table.own_bytes()
            + self.plan.moves.own_bytes()
            + self.buffers.as_ref().map_or(0, Buffers::bytes)
    }

    /// A complete walk that earns the bound of `from`. It ends as soon as ending is worth as much
    /// as going on. Of several best moves it takes the first one in the order of the graph, with
    /// all moves of one outcome before those of two.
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
