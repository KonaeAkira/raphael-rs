//! The last layers that were filled, for a table that does not store them as the fill reads them.
use crate::{
    layout::Layout,
    memory::{Buffer, MemoryBudget, OutOfMemory},
};
use rayon::prelude::*;
use std::{
    cmp::Reverse,
    collections::VecDeque,
    sync::atomic::{AtomicU16, Ordering::Relaxed},
};

/// The number of earlier layers that should keep all rows, so that the buffers take the least memory.
/// The layers before them keep only the rows that a more expensive move reads. `reads` has the
/// highest cost with which a move reads each row, in descending order.
fn full_layers(reads: &[u16]) -> usize {
    let longest = reads.first().copied().unwrap_or(0).into();
    let rows = |full: usize| {
        let read_later = reads.partition_point(|&cost| usize::from(cost) > full);
        // One more buffer has the layer that is being filled.
        reads.len() as u64 * (full as u64 + 1) + read_later as u64 * (longest - full) as u64
    };
    (0..=longest).min_by_key(|&full| rows(full)).unwrap_or(0)
}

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

/// Whether each row should be one of the first, so that the buffers take the least memory. `reads` has
/// the highest cost with which a move reads each row.
pub fn long_reads(reads: &[u16]) -> impl Fn(usize) -> bool {
    let mut sorted = reads.to_vec();
    sorted.sort_unstable_by_key(|&cost| Reverse(cost));
    let full = full_layers(&sorted);
    move |row| usize::from(reads[row]) > full
}

/// Which rows of the earlier layers the fill keeps.
#[derive(Clone, Copy, Debug)]
pub struct Window {
    rows: usize,
    /// The number of earlier layers with all rows.
    pub full: usize,
    /// The number of layers before them that a move can read.
    old: usize,
    /// The number of rows of these old layers. Later rows are only read from the full layers.
    pub old_rows: usize,
}

impl Window {
    /// `reads` has the highest cost with which a move reads each row.
    pub fn new(mut reads: Vec<u16>) -> Self {
        // An old layer keeps all rows before the last one that is read.
        let mut longest = 0;
        for cost in reads.iter_mut().rev() {
            longest = longest.max(*cost);
            *cost = longest;
        }
        let full = full_layers(&reads);
        Self {
            rows: reads.len(),
            full,
            old: usize::from(longest) - full,
            old_rows: reads.partition_point(|&cost| usize::from(cost) > full),
        }
    }

    /// The number of cells of each buffer for the full layers, and then of each one for the old
    /// layers.
    pub fn cells(self, layout: &Layout) -> [impl Iterator<Item = usize>; 2] {
        // One more buffer has the layer that is being filled.
        let rings = [(self.rows, self.full + 1), (self.old_rows, self.old)];
        rings.map(|(rows, count)| {
            (0..count).map(move |t| {
                // A buffer holds layer `t` and then every `count`th layer after it.
                let layers = layout.layers.iter().skip(t).step_by(count);
                let widest = layers.map(|layer| layer.needed.width()).max();
                rows.saturating_mul(widest.unwrap_or(0))
            })
        })
    }
}

/// Buffers that layers use in turn.
struct Ring<V> {
    /// The newest one first.
    layers: VecDeque<Buffer<V>>,
    free: VecDeque<Buffer<V>>,
}

impl<V: Copy> Ring<V> {
    fn new() -> Self {
        Self {
            layers: VecDeque::new(),
            free: VecDeque::new(),
        }
    }

    fn bytes(&self) -> usize {
        let Self { layers, free } = self;
        let places = (layers.capacity() + free.capacity()) * size_of::<Buffer<V>>();
        places + layers.iter().chain(free).map(Buffer::bytes).sum::<usize>()
    }

    /// Allocate the buffers that are missing. `cells` has the number of cells of each buffer.
    fn reserve(
        &mut self,
        memory: &MemoryBudget,
        cells: impl Iterator<Item = usize>,
    ) -> Result<(), OutOfMemory> {
        for cells in cells.skip(self.layers.len() + self.free.len()) {
            self.free.push_back(memory.buffer(cells)?);
        }
        Ok(())
    }
}

/// The last layers that were filled, with the rows in the order of the fill.
pub struct Buffers<V> {
    window: Window,
    /// These have all rows.
    full: Ring<V>,
    /// The layers before `full`, with the first rows.
    old: Ring<V>,
}

impl<V: Copy + Send + Sync> Buffers<V> {
    pub fn new(window: Window) -> Self {
        Self {
            window,
            full: Ring::new(),
            old: Ring::new(),
        }
    }

    pub fn reserve(&mut self, memory: &MemoryBudget, layout: &Layout) -> Result<(), OutOfMemory> {
        let [full, old] = self.window.cells(layout);
        self.full.reserve(memory, full)?;
        self.old.reserve(memory, old)
    }

    pub fn clear(&mut self) {
        *self = Self::new(self.window);
    }

    pub fn bytes(&self) -> usize {
        self.full.bytes() + self.old.bytes()
    }

    /// The memory for the next layer. It can have the values of another layer.
    pub fn next(&mut self) -> Buffer<V> {
        self.full.free.pop_front().expect("a buffer is free")
    }

    /// The newest one first.
    pub fn layers(&self) -> impl Iterator<Item = &Buffer<V>> {
        self.full.layers.iter().chain(&self.old.layers)
    }

    /// Add layer `t`, and drop what no later layer can read.
    pub fn push(&mut self, layer: Buffer<V>, t: usize, layout: &Layout) {
        let Self { window, full, old } = self;
        full.layers.push_front(layer);
        if full.layers.len() <= window.full {
            return;
        }
        let layer = full.layers.pop_back().expect("a layer was added");
        if old.layers.len() == window.old {
            old.free.extend(old.layers.pop_back());
        }
        if let Some(mut rows) = old.free.pop_front() {
            let width = layout.layers[t - window.full].needed.width();
            rows.clear();
            rows.par_extend(layer[..window.old_rows * width].par_iter().copied());
            old.layers.push_front(rows);
        }
        full.free.push_back(layer);
    }
}
