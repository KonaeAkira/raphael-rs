use crate::tropical::graph::NodeId;
use rayon::prelude::*;
use std::collections::TryReserveError;

/// The dimensions of one length of a `LengthTable`.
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

/// One row of values for each node and each path length. Every length has its own allocation, so
/// that freeing the longest lengths never allocates or moves the others.
pub(super) struct LengthTable<T> {
    width: usize,
    size: usize,
    lengths: Vec<Vec<T>>,
}

impl<T: Copy + Send + Sync> LengthTable<T> {
    /// Return `None` if the size of a length overflows.
    pub fn new(shape: Shape) -> Option<Self> {
        Some(Self {
            width: shape.width,
            size: shape.size()?,
            lengths: Vec::new(),
        })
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

    /// Add the next length. `fill` gets the shorter lengths, a node and its new row, where every
    /// value is `initial`.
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
            .enumerate()
            .for_each(|(id, row)| fill(self, NodeId(id), row));
        self.lengths.push(values);
        Ok(())
    }

    /// Free the lengths above `end`.
    pub fn shorten_to(&mut self, end: usize) {
        self.lengths.truncate(end + 1);
    }

    #[inline]
    pub fn row(&self, length: usize, NodeId(id): NodeId) -> &[T] {
        &self.lengths[length][id * self.width..][..self.width]
    }
}
