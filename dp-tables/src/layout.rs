//! Which cells a table has, and how they are stored.
use crate::{
    BLOCK,
    memory::{Buffer, MemoryBudget, OutOfMemory},
};
use std::num::NonZeroUsize;

/// The demands of one layer. Strips from `covering` have whole blocks that line up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Strip {
    lo: usize,
    width: usize,
}

impl Strip {
    /// The demands from 0 to `last`.
    pub fn up_to(last: usize) -> Self {
        Self {
            lo: 0,
            width: last + 1,
        }
    }

    /// The demands from `lo` rounded down to at least `high`, or one block.
    pub fn covering(lo: usize, high: usize) -> Self {
        let lo = lo / BLOCK * BLOCK;
        let blocks = (lo.max(high) - lo) / BLOCK + 1;
        let width = blocks * BLOCK;
        Self { lo, width }
    }

    /// The demands from the first one of both strips to the last one.
    fn union(self, other: Self) -> Self {
        let lo = self.lo.min(other.lo);
        let end = (self.lo + self.width).max(other.lo + other.width);
        let width = end - lo;
        Self { lo, width }
    }

    #[inline]
    pub fn lo(self) -> usize {
        self.lo
    }

    #[inline]
    pub fn width(self) -> usize {
        self.width
    }
}

/// Where the cells of a layer are.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layer {
    /// The demands that the layer needs. A position with less than these is not needed, and one with
    /// more has no walk.
    pub needed: Strip,
    /// The number of rows that the layer needs. They are the first ones of `Rows::stored`.
    pub rows: usize,
    pub group: usize,
    /// The demands of the group.
    pub stored: Strip,
}

impl Layer {
    /// The number of cells of the group that begins with this layer, or `usize::MAX` if it is larger. The
    /// first layer of a group has the most rows.
    pub fn group_cells(&self) -> usize {
        self.rows.saturating_mul(self.stored.width)
    }
}

#[derive(Debug)]
pub(crate) struct Layout {
    pub layers: Buffer<Layer>,
    /// The number of layers in a group. Each cell has the best of their values. Layer 0 shares with no
    /// other layer.
    pub shared: NonZeroUsize,
}

impl Layout {
    /// `layers` has the demands and the number of rows that each layer needs. A layer never needs more
    /// rows than the one before it.
    pub fn new(
        memory: &MemoryBudget,
        layers: impl ExactSizeIterator<Item = (Strip, usize)>,
        shared: NonZeroUsize,
    ) -> Result<Self, OutOfMemory> {
        let layers = layers.enumerate().map(|(t, (needed, rows))| Layer {
            needed,
            rows,
            group: t.div_ceil(shared.get()),
            stored: needed,
        });
        let mut layers = memory.collect(layers)?;
        for group in layers.chunk_by_mut(|a, b| a.group == b.group) {
            let demands = group.iter().map(|layer| layer.needed);
            let demands = demands.reduce(Strip::union).expect("a group has a layer");
            for layer in group {
                layer.stored = demands;
            }
        }
        Ok(Self { layers, shared })
    }

    /// The same cells, but `shared` neighbouring layers share them.
    pub fn share(&self, memory: &MemoryBudget, shared: NonZeroUsize) -> Result<Self, OutOfMemory> {
        let layers = self.layers.iter().map(|layer| (layer.needed, layer.rows));
        Self::new(memory, layers, shared)
    }

    /// Whether neighbouring layers share cells.
    pub fn is_shared(&self) -> bool {
        self.shared > NonZeroUsize::MIN
    }

    /// The number of groups that have the first `count` layers.
    pub fn group_count(&self, count: usize) -> usize {
        self.layers[..count]
            .last()
            .map_or(0, |layer| layer.group + 1)
    }

    /// The number of cells of each group, or `usize::MAX` if it is larger.
    pub fn group_cells(&self) -> impl Iterator<Item = usize> {
        let groups = self.layers.chunk_by(|a, b| a.group == b.group);
        groups.map(|group| group[0].group_cells())
    }

    pub fn bytes(&self) -> usize {
        self.layers.bytes()
    }

    /// The updates of the first `count` layers, as in `Estimate::updates`. `rows` has the last layer and
    /// the number of moves of each row.
    pub fn updates(&self, count: usize, rows: impl Iterator<Item = (u16, usize)>) -> u64 {
        // The cells of a row in the layers before each one. Layer 0 has no updates, because every
        // move costs something.
        let mut cells = vec![0, 0];
        for layer in self.layers[..count].iter().skip(1) {
            cells.push(cells[cells.len() - 1] + layer.needed.width as u64);
        }
        rows.map(|(last, moves)| moves as u64 * cells[count.min(usize::from(last) + 1)])
            .sum()
    }
}
