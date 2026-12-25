use crate::tropical::graph::NodeId;
use rayon::prelude::*;
use std::collections::TryReserveError;

/// The dimensions of one length of a `LengthTable` in which no nodes share a row.
#[derive(Clone, Copy)]
pub(super) struct Shape {
    pub nodes: usize,
    /// The number of values in the row of a node.
    pub width: usize,
}

impl Shape {
    /// The number of values, or `None` if it overflows.
    pub fn size(self) -> Option<usize> {
        self.nodes.checked_mul(self.width)
    }
}

/// Rows of values for each path length. Each node reads one row, and nodes can share a row. Every
/// length has its own allocation, so that freeing the longest lengths never allocates or moves the
/// others.
pub(super) struct LengthTable<T> {
    width: usize,
    size: usize,
    /// The node for which each row is filled.
    owners: Vec<NodeId>,
    /// The row that each node reads, or `None` if node `i` reads row `i`.
    rows: Option<Vec<usize>>,
    lengths: Vec<Vec<T>>,
}

impl<T: Copy + Send + Sync> LengthTable<T> {
    /// Each node reads the row that is filled for `owner(node)`. Return `None` if the size of a
    /// length overflows.
    pub fn new(shape: Shape, owner: impl Fn(NodeId) -> NodeId) -> Option<Self> {
        let mut owners = Vec::new();
        let mut row_of = vec![None; shape.nodes];
        let rows: Vec<_> = (0..shape.nodes)
            .map(|id| {
                let NodeId(owner) = owner(NodeId(id));
                *row_of[owner].get_or_insert_with(|| {
                    owners.push(NodeId(owner));
                    owners.len() - 1
                })
            })
            .collect();
        Some(Self {
            width: shape.width,
            size: owners.len().checked_mul(shape.width)?,
            // Without shared rows, the rows are in the order of the nodes.
            rows: (owners.len() < shape.nodes).then_some(rows),
            owners,
            lengths: Vec::new(),
        })
    }

    /// The number of rows of each length.
    pub fn row_count(&self) -> usize {
        self.owners.len()
    }

    /// The number of values of each length.
    pub fn size(&self) -> usize {
        self.size
    }

    /// The number of lengths. The longest one is `count() - 1`.
    pub fn count(&self) -> usize {
        self.lengths.len()
    }

    pub fn bytes(&self) -> usize {
        self.count() * self.size * size_of::<T>()
    }

    /// Add the next length. `fill` gets the shorter lengths, the owner of a row and its new row,
    /// where every value is `initial`.
    pub fn add(
        &mut self,
        initial: T,
        fill: impl Fn(&Self, NodeId, &mut [T]) + Sync,
    ) -> Result<(), TryReserveError> {
        self.lengths.try_reserve(1)?;
        let mut values = Vec::new();
        values.try_reserve_exact(self.size)?;
        values.resize(self.size, initial);
        values
            .par_chunks_mut(self.width)
            .zip(&self.owners)
            .for_each(|(row, &owner)| fill(self, owner, row));
        self.lengths.push(values);
        Ok(())
    }

    /// Free the lengths above `end`.
    pub fn shorten_to(&mut self, end: usize) {
        self.lengths.truncate(end + 1);
    }

    #[inline]
    pub fn row(&self, length: usize, NodeId(id): NodeId) -> &[T] {
        let row = self.rows.as_ref().map_or(id, |rows| rows[id]);
        &self.lengths[length][row * self.width..][..self.width]
    }
}
