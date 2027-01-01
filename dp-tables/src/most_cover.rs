//! The most demand that a walk can cover with each budget. It limits the demands that a table needs.
//!
//! The nodes of a group are merged into one row. The row has the moves of all of them, so the result
//! can be too high but never too low.
use crate::{
    AtomicFlag, BLOCK as W, BuildError, Refusal,
    graph::NODES_PER_TASK,
    layout::Strip,
    memory::{Buffer, MemoryBudget, OutOfMemory, Tracked, vec_bytes},
};
use rayon::prelude::*;
use std::hash::Hash;
use tropical_algebra::{
    Monomial,
    skyline::{self, Skyline},
};
use wide::u16x8;

/// The number of a row.
#[derive(Clone, Copy, Debug, PartialOrd, Ord, PartialEq, Eq)]
pub struct RowId(pub usize);

/// A move without its score. Unlike a move that fills a table, it can have no cost.
#[derive(Clone, Copy, Debug)]
pub struct Move {
    pub child: RowId,
    pub cover: u16,
    pub cost: u16,
    /// The least budget with this move.
    pub needs: u16,
}

impl Skyline<2> for Move {
    type Context = ();

    fn same_run(self, other: Self) -> bool {
        self.child == other.child
    }

    fn term(self, (): ()) -> Monomial<2> {
        let [cost, needs] = [self.cost, self.needs].map(i32::from);
        Monomial::new(self.cover.into(), [-cost, -needs])
    }
}

#[derive(Clone, Copy)]
enum Walk {
    /// A walk that led to a node and spent the budget. `needs` does not apply, because each move
    /// also had the budget that is left in that node.
    ToNode,
    /// A walk that begins in a node with the budget.
    FromNode,
}

impl Walk {
    /// The least budget with which the walk can make this move.
    fn need(self, m: Move) -> usize {
        match self {
            Self::ToNode => m.cost.into(),
            Self::FromNode => m.cost.max(m.needs).into(),
        }
    }
}

/// The moves of a graph whose rows with the same group are merged.
#[derive(Debug)]
pub struct Merged {
    /// The moves of each row, in the order of their costs. The first row contains the root.
    rows: Tracked<Vec<Vec<Move>>>,
    /// Every row once. Each of the first `ordered` rows comes after the rows that it reads in the
    /// same block. The others read each other in a cycle, or read such a row.
    order: Buffer<usize>,
    ordered: usize,
}

/// The moves that read the block that is being filled. The other moves read earlier blocks.
fn near(moves: &[Move]) -> &[Move] {
    &moves[..moves.partition_point(|m| usize::from(m.cost) < W)]
}

/// Lists of numbers that are next to each other in memory.
struct Lists {
    /// Where each list begins in `items`, and where the last one ends.
    starts: Buffer<usize>,
    items: Buffer<usize>,
}

impl Lists {
    /// Each pair in `items` is the index of a list and an item for it. The items of a list stay in
    /// this order.
    fn new(
        memory: &MemoryBudget,
        count: usize,
        items: impl Iterator<Item = (usize, usize)> + Clone,
    ) -> Result<Self, OutOfMemory> {
        let mut starts = memory.zeroed(count + 1)?;
        for (list, _) in items.clone() {
            starts[list + 1] += 1;
        }
        for list in 0..count {
            starts[list + 1] += starts[list];
        }
        let mut next = memory.collect(starts.iter().copied())?;
        let mut sorted = memory.zeroed(starts[count])?;
        for (list, item) in items {
            sorted[next[list]] = item;
            next[list] += 1;
        }
        Ok(Self {
            starts,
            items: sorted,
        })
    }

    fn of(&self, list: usize) -> &[usize] {
        &self.items[self.starts[list]..self.starts[list + 1]]
    }
}

impl Merged {
    /// Merge the rows with the same group. `rows` has the number and the group of every row, and begins
    /// with the root. The numbers begin at 0, and each occurs once. `moves_of` has the moves of a row,
    /// and all rows together have at most `most_moves`.
    pub fn new<G: Copy + Eq + Hash, I: Iterator<Item = Move>>(
        memory: &MemoryBudget,
        rows: impl ExactSizeIterator<Item = (RowId, G)> + Clone,
        most_moves: usize,
        moves_of: impl Fn(RowId) -> I + Sync,
    ) -> Result<Self, OutOfMemory> {
        let mut index = memory.map(rows.len())?;
        let mut ids = memory.zeroed::<usize>(rows.len())?;
        for (RowId(row), group) in rows.clone() {
            let next = index.count();
            ids[row] = index.get_or_insert(group, next)?;
        }
        let count = index.count();
        drop(index);
        let members = Lists::new(memory, count, rows.map(|(RowId(row), _)| (ids[row], row)))?;
        // A list of moves that grows has room for the first 4 moves, and later for up to 3 times its
        // moves while they are copied.
        let most = most_moves.saturating_mul(3).saturating_add(4 * count);
        let most = most.saturating_mul(size_of::<Move>());
        let lists = count * size_of::<Vec<Move>>();
        let counted = memory.reserve(most.saturating_add(lists))?;
        let merge = |(id, merged): (usize, &mut Vec<Move>)| {
            for &row in members.of(id) {
                for m in moves_of(RowId(row)) {
                    let child = ids[m.child.0];
                    // Skip a move that covers nothing and stays in the same row.
                    if m.cover != 0 || child != id {
                        merged.try_reserve(1)?;
                        merged.push(Move {
                            child: RowId(child),
                            ..m
                        });
                    }
                }
            }
            merged.sort_unstable_by_key(|m| m.child);
            let kept = skyline::remove_covered(merged, ());
            merged.truncate(kept);
            merged.sort_unstable_by_key(|m| m.cost);
            Ok::<_, OutOfMemory>(())
        };
        let mut merged = Tracked::new(Vec::new(), counted);
        merged.try_reserve_exact(count)?;
        merged.resize(count, Vec::new());
        let rows = merged.par_iter_mut().enumerate();
        rows.with_min_len(NODES_PER_TASK).try_for_each(merge)?;
        let moves: usize = merged.iter().map(vec_bytes).sum();
        merged.reservation.try_resize(moves + lists)?;
        let reads = merged.iter().enumerate();
        let reads =
            reads.flat_map(|(row, moves)| near(moves).iter().map(move |m| (m.child.0, row)));
        let readers = Lists::new(memory, count, reads)?;
        let mut unread = memory.collect(merged.iter().map(|moves| near(moves).len()))?;
        let mut order = memory.buffer(count)?;
        for row in 0..count {
            if unread[row] == 0 {
                order.push(row);
            }
        }
        let mut done = 0;
        while let Some(&child) = order.get(done) {
            done += 1;
            for &row in readers.of(child) {
                unread[row] -= 1;
                if unread[row] == 0 {
                    order.push(row);
                }
            }
        }
        // Most moves lead to a later row, so going backwards needs fewer rounds.
        for row in (0..count).rev() {
            if unread[row] != 0 {
                order.push(row);
            }
        }
        Ok(Self {
            rows: merged,
            order,
            ordered: done,
        })
    }

    /// Whether a walk that begins in the root with budget `h` can cover `target`.
    pub fn reaches(
        &self,
        target: usize,
        h: usize,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
    ) -> Result<bool, BuildError> {
        let mut table = Values::new(self.rows.len(), h, memory)?;
        for t in table.budget_blocks() {
            self.fill_block(Walk::FromNode, t, &mut table, stop)?;
            // More budget never covers less.
            let most = Most(table.values[table.position(0, h.min(t + W - 1))]);
            if most.covers(target) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Compute the most that a walk covers from each row with each budget. Every value of `table` must
    /// be 0.
    fn fill(&self, walk: Walk, table: &mut Values, stop: &AtomicFlag) -> Result<(), BuildError> {
        (table.budget_blocks()).try_for_each(|t| self.fill_block(walk, t, table, stop))
    }

    /// Fill the budgets of the block at `t`. The blocks before it must be filled.
    fn fill_block(
        &self,
        walk: Walk,
        t: usize,
        table: &mut Values,
        stop: &AtomicFlag,
    ) -> Result<(), BuildError> {
        if stop.is_set() {
            return Err(BuildError::Interrupted);
        }
        let (ordered, others) = self.order.split_at(self.ordered);
        for &row in ordered {
            raise(row, &self.rows[row], walk, t, table);
        }
        // The first round of the other rows needs all moves. Later rounds need only the moves
        // that read this block. The values only increase and are at most `u16::MAX`, so there
        // is a round that changes nothing.
        let mut changed = false;
        for &row in others {
            changed |= raise(row, &self.rows[row], walk, t, table);
        }
        while changed {
            if stop.is_set() {
                return Err(BuildError::Interrupted);
            }
            changed = false;
            for &row in others {
                changed |= raise(row, near(&self.rows[row]), walk, t, table);
            }
        }
        Ok(())
    }
}

/// Raise the values of `row` in the block at `t` to the best value of `moves`. Return whether a
/// value changed.
fn raise(row: usize, moves: &[Move], walk: Walk, t: usize, table: &mut Values) -> bool {
    let at = table.position(row, t);
    let old = table.block(at);
    let new = moves.iter().fold(old, |best, &m| {
        let need = walk.need(m);
        if need >= t + W {
            return best;
        }
        let from = table.position(m.child.0, t) - usize::from(m.cost);
        let mut after = table.block(from).saturating_add(u16x8::splat(m.cover));
        if need > t {
            let mut valid = after.to_array();
            valid[..need - t].fill(0);
            after = u16x8::new(valid);
        }
        best.max(after)
    });
    table.values[at..at + W].copy_from_slice(&new.to_array());
    new != old
}

/// A value for each budget of each merged row. Each row begins with an unused block, so that a
/// read from up to `W - 1` places before budget 0 stays inside the row.
///
/// Keeping `stride` with the values makes formal verification easier, because every position
/// depends on it.
struct Values {
    stride: usize,
    values: Buffer<u16>,
}

impl Values {
    fn new(rows: usize, h: usize, memory: &MemoryBudget) -> Result<Self, Refusal> {
        let stride = (h / W + 2).checked_mul(W).ok_or(Refusal::TooLarge)?;
        let len = rows.checked_mul(stride).ok_or(Refusal::TooLarge)?;
        let values = memory.zeroed(len)?;
        Ok(Self { stride, values })
    }

    /// The first budget of each block.
    fn budget_blocks(&self) -> impl Iterator<Item = usize> + use<> {
        (0..self.stride - W).step_by(W)
    }

    fn position(&self, row: usize, t: usize) -> usize {
        row * self.stride + W + t
    }

    fn block(&self, at: usize) -> u16x8 {
        let block = self.values[at..].first_chunk();
        u16x8::new(*block.expect("a position is at least `W` before the end"))
    }

    /// The values of each row from budget 0.
    fn rows(&self) -> impl Iterator<Item = &[u16]> {
        self.values.chunks_exact(self.stride).map(|row| &row[W..])
    }
}

/// An upper limit on what a walk covers. `u16::MAX` means that there is no limit.
///
/// The type makes formal verification easier, because only `within` interprets the number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Most(u16);

impl Most {
    /// The part of `target` that the limit allows.
    fn within(self, target: usize) -> usize {
        match self.0 {
            u16::MAX => target,
            value => target.min(value.into()),
        }
    }

    fn covers(self, target: usize) -> bool {
        self.within(target) == target
    }
}

/// The most that a walk covers with each budget up to the budget of the root.
#[derive(Debug)]
pub(crate) struct Reach {
    from_root: Vec<Most>,
    from_any: Vec<Most>,
    /// The most that a walk from the root covers. The last value of `from_root` can be higher, because
    /// `Walk::ToNode` ignores `Move::needs`.
    of_whole_walk: Most,
}

impl Reach {
    /// `h` is the budget of the root.
    pub fn new(
        merged: &Merged,
        h: usize,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
    ) -> Result<Self, BuildError> {
        let mut table = Values::new(merged.rows.len(), h, memory)?;
        merged.fill(Walk::ToNode, &mut table, stop)?;
        let start = table.position(0, 0);
        let from_root = (table.values[start..=start + h].iter())
            .map(|&value| Most(value))
            .collect();
        table.values.fill(0);
        merged.fill(Walk::FromNode, &mut table, stop)?;
        let of_whole_walk = Most(table.values[start + h]);
        let mut from_any = vec![0; h + 1];
        for row in table.rows() {
            for (most, &value) in from_any.iter_mut().zip(row) {
                *most = value.max(*most);
            }
        }
        Ok(Self {
            from_root,
            from_any: from_any.into_iter().map(Most).collect(),
            of_whole_walk,
        })
    }

    /// The demands of the layer with budget `t`. A walk that reaches this layer still has at least
    /// `target` minus the most that it can have covered. It cannot finish if it has more than a walk
    /// from this layer can cover.
    fn strip(&self, t: usize, target: usize) -> Strip {
        let made = self.from_root[self.from_root.len() - 1 - t];
        Strip::covering(
            target - made.within(target),
            self.from_any[t].within(target),
        )
    }

    /// The demands of each layer up to the budget of the root. The first demand never decreases from
    /// one layer to the next.
    ///
    /// Return `None` if the limits show that no walk covers `target`. They can be too high, so a
    /// table can still show this for other graphs.
    pub fn strips(&self, target: usize) -> Option<Vec<Strip>> {
        if !self.of_whole_walk.covers(target) {
            return None;
        }
        let layers = 0..self.from_any.len();
        Some(layers.map(|t| self.strip(t, target)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng, rngs::StdRng};
    use std::{iter::once, ops::Range};

    fn demands(strip: Strip) -> Range<usize> {
        strip.lo()..strip.lo() + strip.width()
    }

    fn a_move(child: usize, cover: u16, cost: u16, needs: u16) -> Move {
        Move {
            child: RowId(child),
            cover,
            cost,
            needs,
        }
    }

    fn reach<G: Copy + Eq + Hash>(
        rows: &[Vec<Move>],
        group: impl Fn(usize) -> G,
        h: usize,
    ) -> Reach {
        let numbered = (0..rows.len()).map(|row| (RowId(row), group(row)));
        let memory = MemoryBudget::unlimited();
        let moves = rows.iter().map(Vec::len).sum();
        let merged = Merged::new(&memory, numbered, moves, |RowId(row)| {
            rows[row].iter().copied()
        });
        Reach::new(&merged.unwrap(), h, &memory, &AtomicFlag::new()).unwrap()
    }

    /// One budget and one row at a time. A move without a cost must lead to a later row.
    fn reference(rows: &[Vec<Move>], h: usize, walk: Walk) -> Vec<Vec<u16>> {
        let mut most = vec![vec![0u16; rows.len()]; h + 1];
        for t in 0..=h {
            for (i, moves) in rows.iter().enumerate().rev() {
                for m in moves {
                    let cost = m.cost;
                    let need = match walk {
                        Walk::ToNode => cost,
                        Walk::FromNode => cost.max(m.needs),
                    };
                    if usize::from(need) <= t {
                        let after = most[t - usize::from(cost)][m.child.0];
                        most[t][i] = most[t][i].max(after.saturating_add(m.cover));
                    }
                }
            }
        }
        most
    }

    #[test]
    fn the_limit_is_exact_and_merging_rows_only_raises_it() {
        let mut rng = StdRng::seed_from_u64(1);
        for _ in 0..200 {
            let n = rng.random_range(1..=12);
            let h = rng.random_range(0..=70);
            let rows: Vec<_> = (0..n)
                .map(|row| {
                    let random_move = |_| {
                        let (child, cover) = (rng.random_range(0..n), rng.random_range(0..=9));
                        let least = u16::from(child <= row);
                        let (cost, needs) =
                            (rng.random_range(least..=20), rng.random_range(0..=30));
                        a_move(child, cover, cost, needs)
                    };
                    (0..4).map(random_move).collect()
                })
                .collect();
            let from_root = reference(&rows, h, Walk::ToNode);
            let from_root: Vec<_> = from_root.iter().map(|row| Most(row[0])).collect();
            let from_any = reference(&rows, h, Walk::FromNode);
            let of_whole_walk = Most(from_any[h][0]);
            let from_any: Vec<_> = (from_any.iter())
                .map(|row| Most(*row.iter().max().unwrap()))
                .collect();

            let exact = reach(&rows, |row| row, h);
            assert_eq!(exact.from_root, from_root);
            assert_eq!(exact.from_any, from_any);
            assert_eq!(exact.of_whole_walk, of_whole_walk);
            let memory = MemoryBudget::unlimited();
            let numbered = (0..n).map(|row| (RowId(row), row));
            let separate = Merged::new(&memory, numbered, 4 * n, |RowId(row)| {
                rows[row].iter().copied()
            });
            let separate = separate.unwrap();
            let most = usize::from(of_whole_walk.0);
            for (target, expected) in [(0, true), (most, true), (most + 1, false)] {
                let reaches = separate.reaches(target, h, &memory, &AtomicFlag::new());
                assert_eq!(reaches, Ok(expected), "{target} of {most}");
            }

            let groups: Vec<_> = (0..n).map(|_| rng.random_range(0..3)).collect();
            let merged = reach(&rows, |row| groups[row], h);
            assert!(merged.from_root.iter().zip(from_root).all(|(&a, b)| a >= b));
            assert!(merged.from_any.iter().zip(from_any).all(|(&a, b)| a >= b));
            assert!(merged.of_whole_walk >= of_whole_walk);
        }
    }

    #[test]
    fn a_strip_covers_the_columns_between_the_two_limits() {
        let reach = Reach {
            from_root: [0, 8, 24, 40].map(Most).to_vec(),
            from_any: [0, 40, 48, 72].map(Most).to_vec(),
            of_whole_walk: Most(72),
        };
        let strips = [0, 1, 2, 3].map(|t| demands(reach.strip(t, 50)));
        // The first columns are 10, 26 to 40, 42 to 48 and 50.
        assert_eq!(strips, [8..16, 24..48, 40..56, 48..56]);
    }

    #[test]
    fn the_largest_budget_is_too_large() {
        let rows = [(RowId(0), ())].into_iter();
        let merged = Merged::new(&MemoryBudget::unlimited(), rows, 1, |_| {
            once(a_move(0, 1, 1, 1))
        });
        let merged = merged.unwrap();
        let memory = MemoryBudget::new(64);
        let reaches = |h| merged.reaches(1, h, &memory, &AtomicFlag::new());
        assert_eq!(reaches(1), Ok(true));
        assert_eq!(reaches(usize::MAX), Err(Refusal::TooLarge.into()));
    }

    #[test]
    fn a_move_before_a_state_can_need_more_budget_than_the_walk_used() {
        let reach = reach(&[vec![a_move(0, 50, 2, 10)]], |row| row, 10);
        assert_eq!(reach.from_root[..5], [0, 0, 50, 50, 100].map(Most));
        assert_eq!(reach.from_any[9..], [0, 50].map(Most));
        assert_eq!(reach.of_whole_walk, Most(50));
        // One move uses 2 of the 10 units and covers 50 of the 70 columns.
        assert!(demands(reach.strip(8, 70)).contains(&20));
    }

    #[test]
    fn a_loop_without_a_delay_that_covers_columns_has_no_limit() {
        let reach = reach(&[vec![a_move(0, 9000, 0, 0)]], |row| row, 4);
        assert_eq!(reach.of_whole_walk, Most(u16::MAX));
    }

    #[test]
    fn a_saturated_limit_keeps_every_column() {
        let strip = reach(&[vec![a_move(0, 40_000, 1, 1)]], |row| row, 4).strip(2, 70_000);
        assert!(demands(strip).contains(&0) && demands(strip).contains(&70_000));
    }
}
