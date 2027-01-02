//! A table before it is filled, and what it will take.
use crate::{
    Complete, Encoding, Node, Outcomes,
    buffers::{Window, highest_costs},
    fill::Moves,
    graph::NodeMap,
    layout::Layout,
    memory::{Buffer, MemoryBudget, OutOfMemory},
    packed_moves::{Move, Packed},
    rows::Rows,
    schedule::Layers,
};
use std::{
    num::NonZeroUsize,
    sync::{Arc, OnceLock},
};

/// What a table will take, before it has any memory.
#[derive(Clone, Copy, Debug)]
pub struct Estimate {
    pub cells: usize,
    /// The table after the fill, without `shared_bytes`.
    pub own_bytes: usize,
    /// What the clones of the plan and their tables also use, without the `NodeMap`. It is a part of
    /// `Shape::bytes`, except for the list of layers if `Plan::share_budgets` made a new one.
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

/// Who writes the first values to the memory of the cells.
#[derive(Clone, Copy, Debug)]
pub(crate) enum FirstWrite {
    /// The operating system zeroes new memory when a thread first writes to it, so the threads that fill
    /// the rows share that work.
    System,
    /// In WebAssembly the allocator would write the zeros, so the fill writes its own values instead.
    Fill,
}

impl FirstWrite {
    pub const DEFAULT: Self = if cfg!(target_family = "wasm") {
        Self::Fill
    } else {
        Self::System
    };
}

/// A table that is not filled. A plan is cheap to clone, so a solver can keep several.
pub struct Plan<N, C: Encoding> {
    pub(crate) cells: C,
    pub(crate) complete: Complete,
    pub(crate) moves: Arc<Moves<C::Weight>>,
    pub(crate) rows: Arc<Rows<N>>,
    pub(crate) layers: Layers,
    pub(crate) layout: Arc<Layout>,
    /// The demand of the root.
    pub(crate) most_demand: usize,
    /// See `Plan::window`. It does not depend on `layout`, so the clones of a plan share it.
    pub(crate) window: Arc<OnceLock<Window>>,
    /// See `Plan::task_cells`.
    pub(crate) task_cells: usize,
    pub(crate) first_write: FirstWrite,
    /// The memory of the graph. It does not count what `window` uses for a moment, which is 2 bytes for
    /// each row.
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
            layout: Arc::clone(&self.layout),
            most_demand: self.most_demand,
            window: Arc::clone(&self.window),
            task_cells: self.task_cells,
            first_write: self.first_write,
            memory: self.memory.clone(),
        }
    }
}

impl<N: Node, C: Encoding> Plan<N, C> {
    /// Store only the best bound for each group of `amounts` neighbouring amounts of budget. This
    /// saves memory and makes the bounds less tight. With 1, no amounts share cells.
    pub fn share_budgets(self, amounts: NonZeroUsize) -> Result<Self, OutOfMemory> {
        let layout = Arc::new(self.layout.share(&self.memory, amounts)?);
        Ok(Self { layout, ..self })
    }

    /// The fewest cells that a thread fills. This changes only the speed.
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
        let own_bytes = (cells.saturating_mul(size)).saturating_add(headers);
        let shared_bytes = self.rows.bytes() + self.layout.bytes();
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
    pub(crate) fn updates(&self, count: usize) -> u64 {
        let rows = self.rows.last.iter().enumerate();
        let rows = rows.map(|(row, &last)| (last, self.moves.count_of(row)));
        self.layout.updates(count, rows)
    }

    /// Whether the table does not store the earlier layers as the fill reads them.
    pub(crate) fn needs_buffers(&self) -> bool {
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

    pub(crate) fn outcome_value(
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
    pub(crate) fn can_end(&self, packed: Packed<C::Weight>, left: usize, missing: usize) -> bool {
        match self.complete {
            Complete::WithLeftovers => packed.child.ends() && missing == 0,
            Complete::Exactly => packed.child.ends() && missing == 0 && left == 0,
            Complete::Whenever => true,
        }
    }
}
