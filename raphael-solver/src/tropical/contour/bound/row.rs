use super::strip::{Lanes, Strip, W};
use std::ops::Range;

/// A cell of the table: whether the craft can finish from a state, and an upper bound on
/// the quality that it can still add. `Scale` converts a cell to quality.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub(super) struct Code(u16);

impl Code {
    pub(super) const CANNOT_FINISH: Self = Self(0);
    /// The target quality or more.
    pub(super) const TARGET: Self = Self(u16::MAX);

    #[inline(always)]
    pub(super) fn max(self, other: Self) -> Self {
        Self(self.0.max(other.0))
    }

    #[cfg(test)]
    pub(super) fn min(self, other: Self) -> Self {
        Self(self.0.min(other.0))
    }

    /// The code before an action that adds `quality`.
    #[inline(always)]
    pub(super) fn before(self, quality: u16) -> Self {
        match self {
            Self::CANNOT_FINISH => self,
            Self(code) => Self(code.saturating_add(quality)),
        }
    }
}

#[derive(Clone, Copy)]
struct CodeBlock(Lanes);

impl CodeBlock {
    #[inline(always)]
    fn load(codes: [Code; W]) -> Self {
        Self(Lanes::new(codes.map(|Code(code)| code)))
    }

    #[inline(always)]
    fn store(self) -> [Code; W] {
        self.0.to_array().map(Code)
    }

    #[inline(always)]
    fn max(self, other: Self) -> Self {
        Self(self.0.max(other.0))
    }

    #[inline(always)]
    fn min(self, other: Self) -> Self {
        Self(self.0.min(other.0))
    }

    /// `Code::before` for each code.
    #[inline(always)]
    fn before(self, quality: Lanes) -> Self {
        let cannot_finish = self.0.simd_eq(Lanes::splat(Code::CANNOT_FINISH.0));
        Self(!cannot_finish & self.0.saturating_add(quality))
    }

    /// The same as `before`, but requires that no code is `CANNOT_FINISH`. The assertion is
    /// what formal verification must prove for the caller.
    #[inline(always)]
    fn before_if_all_finish(self, quality: Lanes) -> Self {
        debug_assert!(!self.store().contains(&Code::CANNOT_FINISH));
        Self(self.0.saturating_add(quality))
    }
}

/// The codes for a target quality. A finish without more quality is `u16::MAX - target`,
/// so that the target is `u16::MAX`. If the target is `u16::MAX`, that finish is 1 instead,
/// because 0 is taken. Every bound below the target is then one point too high.
///
/// Keeping `finish` and `quality` in one type makes formal verification easier, because both
/// must use the same target.
#[derive(Clone, Copy)]
pub(super) struct Scale {
    pub(super) target: u16,
}

impl Scale {
    fn offset(self) -> u16 {
        u16::MAX - self.target
    }

    pub(super) fn finish(self) -> Code {
        Code(self.offset().max(1))
    }

    /// Return `None` if the craft cannot finish. The code must come from this scale.
    #[inline(always)]
    pub(super) fn quality(self, code: Code) -> Option<u32> {
        match code {
            Code::CANNOT_FINISH => None,
            // This cannot underflow, because other codes are not below `finish`.
            Code(code) => Some(u32::from(code - self.offset())),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Added {
    /// In progress columns.
    pub(super) gain: u16,
    pub(super) quality: u16,
}

// A strip reads one shifted interval. Values before it receive
// `prefix_code`. Values beyond it stay untouched.
struct Window {
    head: usize,
    start: usize,
    size: usize,
}

#[inline(always)]
fn window(dst: Strip, src: Strip, gain: u16) -> Window {
    use std::cmp::{max, min};
    let (low, width) = (dst.lo(), dst.width());
    let (from, available) = (src.lo(), src.width());
    let shift = from + gain as usize;
    let terminal = if from == 0 && gain != 0 { 1 } else { 0 };
    let cut = shift + terminal;
    let head = min(cut.saturating_sub(low), width);
    let start = min(max(low, cut) - shift, available);
    let size = min(width - head, available - start);
    Window { head, start, size }
}

// The code for the columns that the action completes, or that lie before `src`.
#[inline(always)]
fn prefix_code(src: SourceRow<'_>, quality: u16, finish: Code) -> Code {
    if src.strip.lo() == 0 {
        src.cells[0].max(finish).before(quality)
    } else {
        Code::TARGET
    }
}

// Raise each cell of `dst` to `Code::before` of the matching cell of `src`.
// In `src`, the cells that can finish come first.
#[inline(always)]
pub(super) fn combine(dst: &mut [Code], src: &[Code], quality: u16) {
    let len = std::cmp::min(dst.len(), src.len());
    let (dst, src) = (&mut dst[..len], &src[..len]);
    let Some(last) = src.last_chunk::<W>() else {
        let mut i = 0;
        while i < len {
            dst[i] = dst[i].max(src[i].before(quality));
            i += 1;
        }
        return;
    };
    let added = Lanes::splat(quality);
    if quality == 0 {
        // Skip the addition, because most actions add no quality.
        merge(dst, src, |child| child);
    } else if last[W - 1] != Code::CANNOT_FINISH {
        merge(dst, src, |child| child.before_if_all_finish(added));
    } else {
        merge(dst, src, |child| child.before(added));
    }
}

// Raise each cell of `dst` to `change` of the matching cell of `src`.
#[inline(always)]
fn merge(dst: &mut [Code], src: &[Code], change: impl Fn(CodeBlock) -> CodeBlock) {
    // Otherwise the last cells would be skipped or mismatched, and the bound too low.
    debug_assert!(dst.len() == src.len() && src.len() >= W);
    let raise = |to: &mut [Code; W], from: &[Code; W]| {
        *to = CodeBlock::load(*to)
            .max(change(CodeBlock::load(*from)))
            .store();
    };
    let (blocks, tail) = dst.as_chunks_mut::<W>();
    let (parts, _) = src.as_chunks::<W>();
    let blocks = &mut blocks[..parts.len()];
    let mut k = 0;
    while k < blocks.len() {
        raise(&mut blocks[k], &parts[k]);
        k += 1;
    }
    if tail.is_empty() {
        return;
    }
    // The last block overlaps the one before it. Raising a cell twice changes nothing.
    if let (Some(to), Some(from)) = (dst.last_chunk_mut(), src.last_chunk()) {
        raise(to, from);
    }
}

// A row of a finished layer. The cells that can finish come first, because they need
// less progress. Formal verification of the shortcut in `combine` needs this order.
// Keeping the strip with the cells makes it easier too, because they must match.
#[derive(Clone, Copy)]
pub(super) struct SourceRow<'a> {
    pub(super) strip: Strip,
    pub(super) cells: &'a [Code],
}

#[inline(always)]
pub(super) fn relax_strip(
    dst: &mut [Code],
    to: Strip,
    row: SourceRow<'_>,
    added: Added,
    finish: Code,
) {
    let from = row.strip;
    // Lets the compiler remove the bounds checks below.
    let (dst, src) = (&mut dst[..to.width()], &row.cells[..from.width()]);
    let Added { gain, quality } = added;
    if gain == 0 {
        // The low of an earlier layer is never above `to.lo()`.
        let skip = std::cmp::min(to.lo() - from.lo(), src.len());
        combine(dst, &src[skip..], quality);
        return;
    }
    let Window { head, start, size } = window(to, from, gain);
    let best = prefix_code(row, quality, finish);
    let mut j = 0;
    while j < head {
        dst[j] = dst[j].max(best);
        j += 1;
    }
    combine(
        &mut dst[head..head + size],
        &src[start..start + size],
        quality,
    );
}

/// One outcome of a touch, for the row that `fill_either` raises. `block` reads it from the
/// earlier row. This allocates nothing, so formal verification does not have to handle a failed
/// allocation.
pub(super) struct OutcomeRow<'a> {
    window: Window,
    /// The code of the columns before the window.
    prefix: Code,
    cells: &'a [Code],
    quality: u16,
}

impl<'a> OutcomeRow<'a> {
    pub(super) fn new(to: Strip, row: SourceRow<'a>, added: Added, finish: Code) -> Self {
        let Added { gain, quality } = added;
        Self {
            window: window(to, row.strip, gain),
            prefix: prefix_code(row, quality, finish),
            cells: row.cells,
            quality,
        }
    }

    /// The codes of the columns of block `i`.
    #[inline(always)]
    fn block(&self, i: usize) -> CodeBlock {
        let at = i * W;
        let Window { head, start, size } = self.window;
        let mut codes = [Code::CANNOT_FINISH; W];
        if at >= head && at + W <= head + size {
            let start = start + at - head;
            codes.copy_from_slice(&self.cells[start..start + W]);
            return CodeBlock::load(codes).before(Lanes::splat(self.quality));
        }
        for (column, code) in (at..).zip(&mut codes) {
            if column < head {
                *code = self.prefix;
            } else if column < head + size {
                *code = self.cells[start + column - head].before(self.quality);
            }
        }
        CodeBlock::load(codes)
    }

    /// The same as `block` for the blocks in `range`. All of them must be in the window.
    #[inline(always)]
    fn blocks(&self, range: Range<usize>) -> impl Iterator<Item = CodeBlock> {
        let Window { head, start, size } = self.window;
        let window = &self.cells[start..start + size];
        let (blocks, _) = window[range.start * W - head..range.end * W - head].as_chunks();
        let quality = Lanes::splat(self.quality);
        blocks
            .iter()
            .map(move |codes| CodeBlock::load(*codes).before(quality))
    }
}

/// Raise each code to the smaller of the two outcomes.
#[inline(always)]
pub(super) fn raise_to_smaller(dst: &mut [[Code; W]], a: &OutcomeRow<'_>, b: &OutcomeRow<'_>) {
    let end = |outcome: &OutcomeRow<'_>| outcome.window.head + outcome.window.size;
    // One of the outcomes cannot finish from this column on.
    let end = end(a).min(end(b));
    let count = end.div_ceil(W).min(dst.len());
    // The blocks from `first` to `last` lie in both windows and need no checks of the columns.
    let first = a.window.head.max(b.window.head).div_ceil(W).min(count);
    let last = (end / W).max(first);
    let raise = |codes: &mut [Code; W], a: CodeBlock, b: CodeBlock| {
        *codes = CodeBlock::load(*codes).max(a.min(b)).store();
    };
    for i in (0..first).chain(last..count) {
        raise(&mut dst[i], a.block(i), b.block(i));
    }
    // If the range is empty, `first * W` can be less than `head`, and `blocks` would underflow.
    if first == last {
        return;
    }
    let earlier = a.blocks(first..last).zip(b.blocks(first..last));
    for (codes, (a, b)) in dst[first..last].iter_mut().zip(earlier) {
        raise(codes, a, b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_updates_match_a_cell_at_a_time_across_strip_boundaries() {
        // Include states that cannot finish and sums that saturate.
        let row = [
            5, 12, 65500, 65535, 6, 8, 7, 99, 8, 65534, 9, 6, 5, 70, 7, 6,
        ];
        for finishable in [0, 3, 8, 12, 16] {
            let mut src = row;
            src[finishable..].fill(0);
            // At the first target, the lowest code is 5, which is also the smallest one in `row`.
            for target in [u16::MAX - 5, u16::MAX] {
                check_packed_updates(src, target);
            }
        }
    }

    fn check_packed_updates(src: [u16; 16], target: u16) {
        let finish = Scale { target }.finish();
        let start: [u16; 24] = std::array::from_fn(|i| if i % 3 == 0 { 7 } else { 0 });
        // Each earlier case: `low`, the source strip, what the arc adds and the expected cells.
        let mut others: Vec<(usize, Strip, Added, [u16; 24])> = Vec::new();
        for (low, from) in [(0, 0), (8, 0), (8, 8), (16, 8)] {
            for gain in [0, 1, 3, 8, 11, 24] {
                for quality in [0, 1, 100] {
                    let added = Added { gain, quality };
                    let mut dst = start.map(Code);
                    let mut expected = start;
                    for (i, cell) in expected.iter_mut().enumerate() {
                        let demand = low + i;
                        let remaining = demand.saturating_sub(usize::from(gain));
                        if remaining < from {
                            *cell = u16::MAX;
                        } else if let Some(&suffix) = src.get(remaining - from) {
                            let terminal = gain > 0 && remaining == 0;
                            let value = suffix.max(if terminal { finish.0 } else { 0 });
                            if value != 0 {
                                *cell = (*cell).max(value.saturating_add(quality));
                            }
                        }
                    }
                    let to = Strip::covering(low, low + dst.len() - 1);
                    let source = Strip::covering(from, from + src.len() - 1);
                    let row = SourceRow {
                        strip: source,
                        cells: &src.map(Code),
                    };
                    others.push((low, source, added, expected));
                    for (_, strip, other, cells) in others.iter().filter(|other| other.0 == low) {
                        let mut raised = start.map(Code);
                        let a = OutcomeRow::new(to, row, added, finish);
                        let b = OutcomeRow::new(
                            to,
                            SourceRow {
                                strip: *strip,
                                ..row
                            },
                            *other,
                            finish,
                        );
                        raise_to_smaller(raised.as_chunks_mut().0, &a, &b);
                        let smaller = std::array::from_fn(|i| Code(expected[i].min(cells[i])));
                        assert_eq!(
                            raised, smaller,
                            "low={low}, from={from}, {gain} {}",
                            other.gain
                        );
                    }
                    relax_strip(&mut dst, to, row, added, finish);
                    assert_eq!(
                        dst,
                        expected.map(Code),
                        "low={low}, from={from}, gain={gain}, quality={quality}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_scale_covers_every_quality_up_to_its_target() {
        for target in [0, 1, 1000, u16::MAX - 1, u16::MAX] {
            let scale = Scale { target };
            // Only the largest target has no room for `CANNOT_FINISH`.
            let excess = u32::from(target == u16::MAX);
            assert_eq!(scale.quality(Code::CANNOT_FINISH), None);
            assert_eq!(scale.quality(Code::TARGET), Some(u32::from(target)));
            for quality in 0..=target {
                let bound = scale.quality(scale.finish().before(quality)).unwrap();
                assert_eq!(bound, (u32::from(quality) + excess).min(u32::from(target)));
            }
        }
    }
}
