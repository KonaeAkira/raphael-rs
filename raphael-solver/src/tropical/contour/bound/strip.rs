//! A range of progress columns. The width is a multiple of the SIMD width and
//! every strip starts at such a multiple, so that whole blocks of two strips
//! line up.
pub(super) use wide::u16x8 as Lanes;

pub(super) const W: usize = 8;

#[derive(Clone, Copy)]
pub(super) struct Strip {
    lo: usize,
    width: usize,
}

impl Strip {
    /// The columns from `lo` rounded down to at least `high`, or one block.
    pub(super) fn covering(lo: usize, high: usize) -> Self {
        let lo = lo / W * W;
        let width = (lo.max(high) + 1 - lo).next_multiple_of(W);
        Self { lo, width }
    }

    pub(super) fn union(self, other: Self) -> Self {
        let lo = self.lo.min(other.lo);
        let end = (self.lo + self.width).max(other.lo + other.width);
        Self {
            lo,
            width: end - lo,
        }
    }

    #[inline(always)]
    pub(super) fn lo(self) -> usize {
        self.lo
    }

    #[inline(always)]
    pub(super) fn width(self) -> usize {
        self.width
    }

    #[inline(always)]
    pub(super) fn contains(self, demand: usize) -> bool {
        demand >= self.lo && demand - self.lo < self.width
    }

    #[cfg(test)]
    pub(super) fn unaligned(lo: usize, width: usize) -> Self {
        Self { lo, width }
    }
}
