//! Which cells a table has, and how they are stored.
use crate::{BLOCK, memory::vec_bytes};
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

/// Layers that share cells.
#[derive(Clone, Copy, Debug)]
struct Group {
    demands: Strip,
    rows: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct Layout {
    pub layers: Vec<Layer>,
    groups: Vec<Group>,
    /// The number of layers in a group. Each cell has the best of their values. Layer 0 shares with no
    /// other layer.
    pub shared: NonZeroUsize,
}

impl Layout {
    /// `layers` has the demands and the number of rows that each layer needs. A layer never needs more
    /// rows than the one before it.
    pub fn new(layers: impl Iterator<Item = (Strip, usize)>, shared: NonZeroUsize) -> Self {
        let mut groups: Vec<Group> = Vec::new();
        let layers = layers.enumerate().map(|(t, (needed, rows))| {
            let group = t.div_ceil(shared.get());
            if group == groups.len() {
                // The first layer of a group has the most rows.
                let demands = needed;
                groups.push(Group { demands, rows });
            } else {
                let Group { demands, .. } = &mut groups[group];
                *demands = demands.union(needed);
            }
            Layer {
                needed,
                rows,
                group,
                stored: needed,
            }
        });
        let mut layers: Vec<_> = layers.collect();
        groups.shrink_to_fit();
        for layer in &mut layers {
            layer.stored = groups[layer.group].demands;
        }
        Self {
            layers,
            groups,
            shared,
        }
    }

    /// The same cells, but `shared` neighbouring layers share them.
    pub fn share(&self, shared: NonZeroUsize) -> Self {
        let layers = self.layers.iter().map(|layer| (layer.needed, layer.rows));
        Self::new(layers, shared)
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
        let groups = self.groups.iter();
        groups.map(|group| group.rows.saturating_mul(group.demands.width))
    }

    pub fn bytes(&self) -> usize {
        vec_bytes(&self.layers) + vec_bytes(&self.groups)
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
