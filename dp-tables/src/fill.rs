//! The fill. Each cell gets the best over all moves of an earlier cell plus the score of the move.
use crate::{
    BLOCK, Complete, Encoding, Node, Outcomes, Plan,
    graph::EdgeId,
    layout::Strip,
    memory::{Buffer, MemoryBudget, OutOfMemory},
    stages::{Move, Packed},
};
use rayon::prelude::*;
use std::{ops::Range, sync::Arc};

/// The default of `Plan::task_cells`. Every layer waits for all of its rows, so waking threads
/// for less would cost more than it saves.
pub(crate) const TASK_CELLS: usize = 1024;

/// The moves of the rows of a plan.
pub(crate) enum Moves<W> {
    /// See `MoveStorage::Own`.
    Own(MoveList<W>),
    /// See `MoveStorage::SharedShape`.
    Shared {
        list: Arc<MoveList<()>>,
        /// The weights of `MoveList::singles`.
        singles: Buffer<W>,
        /// The weights of `MoveList::pairs`.
        pairs: Buffer<[W; 2]>,
    },
}

/// The moves of all rows. The edges are in lists of their own, because the fill does not read them.
pub(crate) struct MoveList<W> {
    singles: Buffer<Packed<W>>,
    single_edges: Buffer<EdgeId>,
    pairs: Buffer<[Packed<W>; 2]>,
    pair_edges: Buffer<[EdgeId; 2]>,
    /// Where the moves of each row end in `singles` and `pairs`. The first entry is for the moves
    /// before row 0.
    ends: Buffer<[usize; 2]>,
    /// The highest cost of a move.
    most_cost: usize,
}

impl<W: Copy> MoveList<W> {
    /// An empty list with room for this many rows and moves.
    pub fn with_room(
        memory: &MemoryBudget,
        rows: usize,
        [singles, pairs]: [usize; 2],
    ) -> Result<Self, OutOfMemory> {
        let mut ends = memory.buffer(rows + 1)?;
        ends.push([0; 2]);
        Ok(Self {
            singles: memory.buffer(singles)?,
            single_edges: memory.buffer(singles)?,
            pairs: memory.buffer(pairs)?,
            pair_edges: memory.buffer(pairs)?,
            ends,
            most_cost: 0,
        })
    }

    /// Add the moves of the next row. The list must have room for them.
    pub fn push_row(&mut self, moves: impl IntoIterator<Item = Move<W>>) {
        for outcomes in moves {
            for (packed, _) in outcomes.as_slice() {
                self.most_cost = self.most_cost.max(packed.cost.into());
            }
            match outcomes {
                Outcomes::Single((packed, edge)) => {
                    self.singles.push(packed);
                    self.single_edges.push(edge);
                }
                Outcomes::Worst([(a, edge_a), (b, edge_b)]) => {
                    self.pairs.push([a, b]);
                    self.pair_edges.push([edge_a, edge_b]);
                }
            }
        }
        self.ends.push([self.singles.len(), self.pairs.len()]);
    }

    /// The rows of all `parts`, one part after the other.
    pub fn concat(memory: &MemoryBudget, parts: &[Self]) -> Result<Self, OutOfMemory>
    where
        W: Copy,
    {
        let count = |len: fn(&Self) -> usize| parts.iter().map(len).sum();
        let mut all = Self::with_room(
            memory,
            count(|part| part.ends.len() - 1),
            [
                count(|part| part.singles.len()),
                count(|part| part.pairs.len()),
            ],
        )?;
        for part in parts {
            let [singles, pairs] = [all.singles.len(), all.pairs.len()];
            let ends = part.ends[1..].iter();
            all.ends
                .extend(ends.map(|end| [end[0] + singles, end[1] + pairs]));
            all.singles.extend(part.singles.iter().copied());
            all.single_edges.extend(part.single_edges.iter().copied());
            all.pairs.extend(part.pairs.iter().copied());
            all.pair_edges.extend(part.pair_edges.iter().copied());
            all.most_cost = all.most_cost.max(part.most_cost);
        }
        Ok(all)
    }

    /// Where the moves of `row` are in `singles` and in `pairs`.
    fn ranges(&self, row: usize) -> [Range<usize>; 2] {
        let [from, to] = [self.ends[row], self.ends[row + 1]];
        [from[0]..to[0], from[1]..to[1]]
    }

    pub fn bytes(&self) -> usize {
        let Self {
            singles,
            single_edges,
            pairs,
            pair_edges,
            ends,
            most_cost: _,
        } = self;
        singles.bytes() + single_edges.bytes() + pairs.bytes() + pair_edges.bytes() + ends.bytes()
    }
}

impl<W: Copy> Moves<W> {
    /// The moves of `list` with the weights that `weight` gives to their edges.
    pub fn shared(
        memory: &MemoryBudget,
        list: &Arc<MoveList<()>>,
        weight: impl Fn(EdgeId) -> W,
    ) -> Result<Self, OutOfMemory> {
        let singles = list.single_edges.iter().map(|&edge| weight(edge));
        let pairs = list.pair_edges.iter().map(|pair| pair.map(&weight));
        Ok(Self::Shared {
            singles: memory.collect(singles)?,
            pairs: memory.collect(pairs)?,
            list: Arc::clone(list),
        })
    }

    /// The moves of `row` with their edges, first those with one outcome and then those with two.
    pub fn with_edges(&self, row: usize) -> impl Iterator<Item = Move<W>> {
        let [singles, pairs] = match self {
            Self::Own(list) => list.ranges(row),
            Self::Shared { list, .. } => list.ranges(row),
        };
        let single = move |i: usize| match self {
            Self::Own(list) => (list.singles[i], list.single_edges[i]),
            Self::Shared { list, singles, .. } => (
                list.singles[i].with_weight(singles[i]),
                list.single_edges[i],
            ),
        };
        let pair = move |i: usize| {
            [0, 1].map(|outcome| match self {
                Self::Own(list) => (list.pairs[i][outcome], list.pair_edges[i][outcome]),
                Self::Shared { list, pairs, .. } => (
                    list.pairs[i][outcome].with_weight(pairs[i][outcome]),
                    list.pair_edges[i][outcome],
                ),
            })
        };
        let singles = singles.map(move |i| Outcomes::Single(single(i)));
        singles.chain(pairs.map(move |i| Outcomes::Worst(pair(i))))
    }

    fn most_cost(&self) -> usize {
        match self {
            Self::Own(list) => list.most_cost,
            Self::Shared { list, .. } => list.most_cost,
        }
    }

    /// The number of moves of `row`. A move with two outcomes counts twice.
    pub fn count_of(&self, row: usize) -> usize {
        let [singles, pairs] = match self {
            Self::Own(list) => list.ranges(row),
            Self::Shared { list, .. } => list.ranges(row),
        };
        singles.len() + 2 * pairs.len()
    }

    /// The memory of the moves.
    pub fn bytes(&self) -> usize {
        let shared = match self {
            Self::Own(_) => 0,
            Self::Shared { list, .. } => list.bytes(),
        };
        shared + self.own_bytes()
    }

    /// The memory of the moves, without the list that other plans also use.
    pub fn own_bytes(&self) -> usize {
        match self {
            Self::Own(list) => list.bytes(),
            Self::Shared { singles, pairs, .. } => singles.bytes() + pairs.bytes(),
        }
    }
}

/// The values that a move gives to the columns of a row. The move gives nothing to the columns after
/// `cells`.
struct Source<'a, C: Encoding> {
    /// The number of columns before those of `cells`.
    covered: usize,
    /// The value for each of these columns. It includes the weight of the move.
    covered_value: C::Cell,
    /// The earlier cells for the next columns.
    cells: &'a [C::Cell],
    weight: C::Weight,
}

impl<C: Encoding> Source<'_, C> {
    /// The column after the last one with a value.
    fn end(&self) -> usize {
        self.covered + self.cells.len()
    }

    fn value(&self, encoding: C, column: usize) -> C::Cell {
        column
            .checked_sub(self.covered)
            .map_or(self.covered_value, |i| {
                encoding.earn(self.cells[i], self.weight)
            })
    }

    #[inline]
    fn raise(&self, encoding: C, row: &mut [C::Cell]) {
        let (covered, others) = row.split_at_mut(self.covered);
        for cell in covered {
            *cell = encoding.better(*cell, self.covered_value);
        }
        encoding.raise(&mut others[..self.cells.len()], self.cells, self.weight);
    }

    /// Raise each cell of `row` to the worse value of the two moves.
    // Many tables have no moves with two outcomes.
    #[cold]
    #[inline(never)]
    fn raise_to_worse(&self, other: &Self, encoding: C, row: &mut [C::Cell]) {
        // From this column on, one of the moves gives nothing.
        let end = self.end().min(other.end());
        let row = &mut row[..end];
        let first = self.covered.max(other.covered).min(end);
        let worse = |column| {
            let [a, b] = [self, other].map(|source| source.value(encoding, column));
            encoding.worse(a, b)
        };
        // The last columns are fewer than a block.
        let blocks_end = end - (end - first) % BLOCK;
        for column in (0..first).chain(blocks_end..end) {
            row[column] = encoding.better(row[column], worse(column));
        }
        // If a move covers all columns up to `end`, there are no blocks.
        let blocks = row[first..blocks_end].as_chunks_mut().0;
        let [a, b] = [self, other]
            .map(|source| source.cells[first.saturating_sub(source.covered)..].as_chunks());
        for ((block, x), y) in blocks.iter_mut().zip(a.0).zip(b.0) {
            encoding.raise_to_worse(block, (x, self.weight), (y, other.weight));
        }
    }
}

/// An earlier layer, as the moves to a row of `width` columns read it.
struct Earlier<'a, C: Encoding> {
    cells: &'a [C::Cell],
    /// The number of columns of each row in `cells`.
    len: usize,
    /// The value of the columns before the first one of these rows, or `None` if that is demand 0.
    before: Option<C::Cell>,
    /// The value of a walk that ends in this layer, or `None` if no walk can or these rows do not have
    /// demand 0.
    end: Option<C::Cell>,
    /// The number of columns of these rows before the first one of the new row.
    offset: usize,
    /// The columns of a row in `cells` that a move without cover reads.
    uncovered: Range<usize>,
    width: usize,
}

impl<'a, C: Encoding> Earlier<'a, C> {
    /// `cells` has rows with the demands of `from`.
    fn new(encoding: C, cells: &'a [C::Cell], [from, to]: [Strip; 2], can_end: bool) -> Self {
        // With other strips, the values of a move could be too low.
        assert!(from.lo() <= to.lo(), "the new row begins too early");
        let has_first = from.lo() == 0;
        let offset = to.lo() - from.lo();
        let start = offset.min(from.width());
        Self {
            cells,
            len: from.width(),
            before: (!has_first).then(|| encoding.most()),
            end: (can_end && has_first).then(|| encoding.complete()),
            offset,
            uncovered: start..from.width().min(start + to.width()),
            width: to.width(),
        }
    }

    /// The values that `m` gives. Column `c` reads column `c - m.cover` of the child. If a walk can end
    /// with the move, it can end with every column that the move covers.
    #[inline]
    fn source(&self, encoding: C, m: Packed<C::Weight>) -> Source<'a, C> {
        let first = m.child.row() as usize * self.len;
        let cover = usize::from(m.cover);
        // Most moves cover nothing.
        if cover == 0 && !m.child.ends() {
            let Range { start, end } = self.uncovered;
            return Source {
                covered: 0,
                covered_value: encoding.most(),
                cells: &self.cells[first + start..first + end],
                weight: m.weight,
            };
        }
        let row = &self.cells[first..][..self.len];
        let end = self.end.filter(|_| m.child.ends());
        // If a walk can end here, column `cover` gets the same value as the columns before it.
        let start = usize::from(end.is_some());
        let covered = (cover + start).saturating_sub(self.offset).min(self.width);
        // The first column of the child that the new row reads.
        let start = start.max(self.offset.saturating_sub(cover)).min(row.len());
        let value = match end {
            Some(end) => encoding.better(row[0], end),
            None => self.before.unwrap_or(row[0]),
        };
        let size = (self.width - covered).min(row.len() - start);
        Source {
            covered,
            covered_value: encoding.earn(value, m.weight),
            cells: &row[start..][..size],
            weight: m.weight,
        }
    }
}

impl<N: Node, C: Encoding> Plan<N, C> {
    /// Write the first `rows` rows of layer `t` into `layer`, which can have the values of another
    /// layer or zeros. `earlier` has the layers before it, the newest one first, at least as far back as a move
    /// reads.
    pub(crate) fn fill_layer<'a>(
        &self,
        t: usize,
        rows: usize,
        earlier: impl Iterator<Item = &'a Buffer<C::Cell>>,
        layer: &mut Buffer<C::Cell>,
    ) where
        C: 'a,
    {
        let to = self.layout.layers[t].needed;
        let layers = (0..t).rev().take(self.moves.most_cost());
        let earlier = layers.zip(earlier).map(|(left, cells)| {
            let from = self.layout.layers[left].needed;
            let can_end = match self.complete {
                Complete::WithLeftovers => true,
                Complete::Exactly => left == 0,
                // Every cell already allows a walk to end.
                Complete::Whenever => false,
            };
            Earlier::new(self.cells, cells, [from, to], can_end)
        });
        let earlier: Vec<_> = earlier.collect();
        let size = rows * to.width();
        let old = layer.len().min(size);
        layer.resize(size, self.nothing());
        let cells = Cells {
            t,
            width: to.width(),
            old,
            cells: layer,
        };
        match &*self.moves {
            Moves::Own(list) => self.fill_rows(&earlier, cells, |row| {
                let [singles, pairs] = list.ranges(row);
                let singles = list.singles[singles].iter().copied();
                (singles, list.pairs[pairs].iter().copied())
            }),
            Moves::Shared {
                list,
                singles: single_weights,
                pairs: pair_weights,
            } => self.fill_rows(&earlier, cells, |row| {
                let [singles, pairs] = list.ranges(row);
                let single_weights = &single_weights[singles.clone()];
                let pair_weights = &pair_weights[pairs.clone()];
                let singles = list.singles[singles].iter().zip(single_weights);
                let pairs = list.pairs[pairs].iter().zip(pair_weights);
                (
                    singles.map(|(packed, &weight)| packed.with_weight(weight)),
                    pairs.map(|([a, b], &[x, y])| [a.with_weight(x), b.with_weight(y)]),
                )
            }),
        }
    }

    /// `earlier` has the layers before `layer`, the newest one first. `moves` returns the moves with one
    /// outcome and those with two of a row.
    fn fill_rows<S, P>(
        &self,
        earlier: &[Earlier<'_, C>],
        layer: Cells<'_, C::Cell>,
        moves: impl Fn(usize) -> (S, P) + Sync,
    ) where
        S: Iterator<Item = Packed<C::Weight>>,
        P: Iterator<Item = [Packed<C::Weight>; 2]>,
    {
        let Cells {
            t,
            width,
            old,
            cells,
        } = layer;
        // `None` if the move needs more budget.
        let source = |m: Packed<C::Weight>| {
            (usize::from(m.needs) <= t)
                .then(|| earlier[usize::from(m.cost) - 1].source(self.cells, m))
        };
        cells
            .par_chunks_exact_mut(width)
            .zip(&self.rows.last[..])
            .enumerate()
            .with_min_len(self.rows_per_task(width))
            // No move from a needed cell leads to the rows that are left out.
            .filter(|&(_, (_, &last))| t <= last.into())
            .for_each(|(row, (cells, _))| {
                if row * width < old {
                    cells.fill(self.nothing());
                }
                let (singles, pairs) = moves(row);
                for m in singles {
                    if let Some(source) = source(m) {
                        source.raise(self.cells, cells);
                    }
                }
                for [a, b] in pairs {
                    if let (Some(a), Some(b)) = (source(a), source(b)) {
                        a.raise_to_worse(&b, self.cells, cells);
                    }
                }
            });
    }
}

/// The layer that is being filled.
struct Cells<'a, V> {
    t: usize,
    width: usize,
    /// The number of cells that have the values of another layer or zeros. The others have the value of a
    /// cell to which no move leads.
    old: usize,
    cells: &'a mut [V],
}
