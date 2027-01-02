//! How a cell stores a bound. An encoding is a value and not only a type, because `Capped` needs its
//! cap.
use bytemuck::Zeroable;
use wide::u16x8;

/// The number of cells that `Encoding::raise` handles together.
pub const BLOCK: usize = 8;

pub trait Encoding: Copy + Send + Sync {
    type Cell: Copy + Send + Sync + Zeroable;
    /// The packed form of a `Score` in a move.
    type Weight: Copy + Send + Sync;
    /// What the solver gives for a move and gets from a lookup.
    type Score: Copy;

    /// No walk completes.
    fn no_walk(self) -> Self::Cell;
    /// A walk that ends here.
    fn complete(self) -> Self::Cell;
    /// At least the value of every walk.
    fn most(self) -> Self::Cell;

    /// Pack the score of a move. If the weight cannot hold it exactly, the weight must be worth at
    /// least as much.
    fn weight(self, score: Self::Score) -> Self::Weight;

    fn earn(self, cell: Self::Cell, weight: Self::Weight) -> Self::Cell;
    fn better(self, a: Self::Cell, b: Self::Cell) -> Self::Cell;
    fn worse(self, a: Self::Cell, b: Self::Cell) -> Self::Cell;

    fn is_at_least(self, a: Self::Weight, b: Self::Weight) -> bool;

    /// Whether no walk of `moves` moves can make `no_walk` look like a score.
    fn has_headroom(self, moves: usize, weights: impl Iterator<Item = Self::Weight>) -> bool;

    /// `None` for `no_walk`.
    fn score(self, cell: Self::Cell) -> Option<Self::Score>;

    /// Raise each cell of `row` to the value next to it in `from` plus `weight`. This is the hot
    /// loop of the fill. An encoding can replace it with vector instructions. Both slices must have
    /// the same length.
    #[inline]
    fn raise(self, row: &mut [Self::Cell], from: &[Self::Cell], weight: Self::Weight) {
        raise_blocks(
            row,
            from,
            |cell, value| self.better(cell, self.earn(value, weight)),
            |block, from| {
                for (cell, &value) in block.iter_mut().zip(from) {
                    *cell = self.better(*cell, self.earn(value, weight));
                }
            },
        );
    }

    /// `raise` for a block of a move with two outcomes. Each cell gets the worse one.
    #[inline]
    fn raise_to_worse(
        self,
        row: &mut [Self::Cell; BLOCK],
        a: (&[Self::Cell; BLOCK], Self::Weight),
        b: (&[Self::Cell; BLOCK], Self::Weight),
    ) {
        for ((cell, &x), &y) in row.iter_mut().zip(a.0).zip(b.0) {
            *cell = self.better(*cell, self.worse(self.earn(x, a.1), self.earn(y, b.1)));
        }
    }
}

/// Raise each cell of `row` with the value next to it in `from`: whole blocks with `raise_block`, and
/// the cells of a row that is shorter than a block with `raise`. Both slices must have the same length.
#[inline]
fn raise_blocks<T: Copy>(
    row: &mut [T],
    from: &[T],
    raise: impl Fn(T, T) -> T,
    raise_block: impl Fn(&mut [T; BLOCK], &[T; BLOCK]),
) {
    // With equal lengths, the compiler counts the blocks only once.
    let from = &from[..row.len()];
    let Some(last) = from.last_chunk() else {
        for (cell, &value) in row.iter_mut().zip(from) {
            *cell = raise(*cell, value);
        }
        return;
    };
    let (blocks, rest) = row.as_chunks_mut();
    let is_whole = rest.is_empty();
    for (block, from) in blocks.iter_mut().zip(from.as_chunks().0) {
        raise_block(block, from);
    }
    // The last block overlaps the one before it. Raising a cell twice changes nothing.
    if !is_whole && let Some(block) = row.last_chunk_mut() {
        raise_block(block, last);
    }
}

/// An encoding with one score in each cell. `Growing::best_walk` finds a walk by its score. The cells
/// of `FourPoints` have the best scores of four different walks, so no single walk has them.
pub trait OneScore: Encoding<Cell: Eq> {}
impl OneScore for Points {}
impl OneScore for Capped {}

/// An `i32` that can be negative.
#[derive(Clone, Copy, Debug)]
pub struct Points;

const LEAST: i32 = -1_000_000_000;

impl Encoding for Points {
    type Cell = i32;
    type Weight = i32;
    type Score = i32;

    fn no_walk(self) -> i32 {
        LEAST
    }

    fn complete(self) -> i32 {
        0
    }

    fn most(self) -> i32 {
        -LEAST
    }

    fn weight(self, score: i32) -> i32 {
        score
    }

    #[inline]
    fn earn(self, cell: i32, weight: i32) -> i32 {
        cell + weight
    }

    #[inline]
    fn better(self, a: i32, b: i32) -> i32 {
        a.max(b)
    }

    #[inline]
    fn worse(self, a: i32, b: i32) -> i32 {
        a.min(b)
    }

    fn is_at_least(self, a: i32, b: i32) -> bool {
        a >= b
    }

    /// The sum of the weights of a walk stays below a third of `LEAST`, so `score` can tell the two
    /// kinds of cells apart at a half.
    fn has_headroom(self, moves: usize, weights: impl Iterator<Item = i32>) -> bool {
        let largest = weights.map(i32::unsigned_abs).max();
        u64::from(largest.unwrap_or(0)) * (moves as u64) < u64::from(LEAST.unsigned_abs()) / 3
    }

    fn score(self, cell: i32) -> Option<i32> {
        (cell >= LEAST / 2).then_some(cell)
    }
}

/// A `u16` that counts up to `cap` and stops there.
#[derive(Clone, Copy, Debug)]
pub struct Capped {
    pub cap: u16,
}

impl Capped {
    fn offset(self) -> u16 {
        u16::MAX - self.cap
    }
}

impl Encoding for Capped {
    type Cell = u16;
    type Weight = u16;
    type Score = i32;

    fn no_walk(self) -> u16 {
        0
    }

    /// This is 1 if the cap is `u16::MAX`, because 0 is taken. The bound is then one too high.
    fn complete(self) -> u16 {
        self.offset().max(1)
    }

    fn most(self) -> u16 {
        u16::MAX
    }

    /// A score above the cap reaches it from every cell, so it counts as the cap. A negative
    /// score counts as 0, which can only raise the bound.
    fn weight(self, score: i32) -> u16 {
        score.clamp(0, i32::from(self.cap)) as u16
    }

    #[inline]
    fn earn(self, cell: u16, weight: u16) -> u16 {
        // With an early return for 0, LLVM handles the cells one at a time.
        let earned = cell.saturating_add(weight);
        if cell == 0 { 0 } else { earned }
    }

    #[inline]
    fn better(self, a: u16, b: u16) -> u16 {
        a.max(b)
    }

    #[inline]
    fn worse(self, a: u16, b: u16) -> u16 {
        a.min(b)
    }

    fn is_at_least(self, a: u16, b: u16) -> bool {
        a >= b
    }

    // In `from`, the cells with a walk come first, because a walk that covers a demand also covers the
    // lower ones.
    #[inline]
    fn raise(self, row: &mut [u16], from: &[u16], weight: u16) {
        let added = u16x8::splat(weight);
        let raise = |cell, value| self.better(cell, self.earn(value, weight));
        let store = |block: &mut [u16; BLOCK], values: u16x8| {
            *block = u16x8::new(*block).max(values).to_array();
        };
        if weight == 0 {
            raise_blocks(row, from, raise, |to, from| store(to, u16x8::new(*from)));
        } else if from.last() != Some(&0) {
            debug_assert!(!from.contains(&0));
            raise_blocks(row, from, raise, |to, from| {
                store(to, u16x8::new(*from).saturating_add(added));
            });
        } else {
            raise_blocks(row, from, raise, |to, from| {
                store(to, earn_all(*from, added))
            });
        }
    }

    #[inline]
    fn raise_to_worse(
        self,
        row: &mut [u16; BLOCK],
        a: (&[u16; BLOCK], u16),
        b: (&[u16; BLOCK], u16),
    ) {
        let [a, b] = [a, b].map(|(cells, weight)| earn_all(*cells, u16x8::splat(weight)));
        *row = u16x8::new(*row).max(a.min(b)).to_array();
    }

    /// `earn` leaves `no_walk` as it is.
    fn has_headroom(self, _: usize, _: impl Iterator<Item = u16>) -> bool {
        true
    }

    fn score(self, cell: u16) -> Option<i32> {
        (cell != 0).then(|| i32::from(cell - self.offset()))
    }
}

/// `Capped::earn` for a block. Without these vectors, LLVM loads the cells one at a time in some loops.
#[inline]
fn earn_all(cells: [u16; BLOCK], weight: u16x8) -> u16x8 {
    let cells = u16x8::new(cells);
    !cells.simd_eq(u16x8::splat(0)) & cells.saturating_add(weight)
}

/// Four independent `Points` for each cell, for four questions about the same walks.
#[derive(Clone, Copy, Debug)]
pub struct FourPoints;

impl Encoding for FourPoints {
    type Cell = [i32; 4];
    type Weight = [i32; 4];
    type Score = [i32; 4];

    fn no_walk(self) -> [i32; 4] {
        [LEAST; 4]
    }

    fn complete(self) -> [i32; 4] {
        [0; 4]
    }

    fn most(self) -> [i32; 4] {
        [-LEAST; 4]
    }

    fn weight(self, score: [i32; 4]) -> [i32; 4] {
        score
    }

    #[inline]
    fn earn(self, cell: [i32; 4], weight: [i32; 4]) -> [i32; 4] {
        std::array::from_fn(|i| cell[i] + weight[i])
    }

    #[inline]
    fn better(self, a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
        std::array::from_fn(|i| a[i].max(b[i]))
    }

    #[inline]
    fn worse(self, a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
        std::array::from_fn(|i| a[i].min(b[i]))
    }

    fn is_at_least(self, a: [i32; 4], b: [i32; 4]) -> bool {
        a.iter().zip(b).all(|(&a, b)| a >= b)
    }

    fn has_headroom(self, moves: usize, weights: impl Iterator<Item = [i32; 4]>) -> bool {
        Points.has_headroom(moves, weights.flatten())
    }

    /// Whether a walk exists does not depend on the weights, so all lanes agree.
    fn score(self, cell: [i32; 4]) -> Option<[i32; 4]> {
        Points.score(cell[0]).map(|_| cell)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_blocks_match_single_cells() {
        let cells = Capped { cap: 65_000 };
        let values = [
            65_535, 65_534, 65_500, 9_000, 700, 99, 70, 12, 9, 8, 8, 7, 6, 6, 5, 5,
        ];
        let before: [u16; 16] = std::array::from_fn(|i| [0, 6, 65_535, 300][i % 4]);
        for with_walk in 0..=values.len() {
            let mut from = values;
            from[with_walk..].fill(0);
            for weight in [0, 1, 40, 65_000] {
                for len in 0..=from.len() {
                    let mut row = before;
                    cells.raise(&mut row[..len], &from[..len], weight);
                    for i in 0..len {
                        let earned = cells.earn(from[i], weight);
                        assert_eq!(row[i], cells.better(before[i], earned));
                    }
                    assert_eq!(row[len..], before[len..]);
                }
                let mut row = *before.first_chunk().unwrap();
                let [a, b] = [from.first_chunk().unwrap(), from.last_chunk().unwrap()];
                cells.raise_to_worse(&mut row, (a, weight), (b, 3));
                for i in 0..BLOCK {
                    let worse = cells.worse(cells.earn(a[i], weight), cells.earn(b[i], 3));
                    assert_eq!(row[i], cells.better(before[i], worse));
                }
            }
        }
    }
}
