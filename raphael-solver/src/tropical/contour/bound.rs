//! An upper bound for every finishing suffix, over all lengths.
//! A discrete budget pools CP and durability. Progress is rounded to a grid.
//! If no grid fits, the proof can use the requested cap as a constant upper bound.
mod strip;

use super::policy;
use crate::actions::ActionCombo;
#[cfg(test)]
use crate::tropical::Query;
use crate::tropical::algebra::{self, MaxPlus, Monomial};
use crate::tropical::bound_table::{Finished, FrozenBound};
use crate::tropical::graph::{self, GraphError, Moves, Node, NodeId, Relaxation, Step, WorstCase};
use crate::tropical::number::{Number, durability_units};
use crate::tropical::repair::Repair;
use crate::tropical::skyline::{self, Skyline};
use crate::tropical::state_block::{StateBlock, StatesAfter};
use crate::tropical::{CheckedSettings, Statistics};
use crate::{AtomicFlag, SolverException};
use raphael_sim::*;
use rayon::prelude::*;
use std::cmp::Reverse;
use std::num::NonZeroUsize;
use std::ops::Range;
use strip::Strip;
use wide::i32x8;

const W: usize = 8;

/// Why a table was not built. Cancellation is a `SolverException` instead,
/// because no other table should be tried after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// More than `GRAPH_LIMIT` effect states.
    GraphTooLarge,
    /// More than `TABLE_CELLS` cells.
    TableTooLarge,
    OutOfMemory,
    /// A value does not fit its packed type, or no offsets were found that
    /// make every delay positive.
    Unrepresentable,
}

#[derive(Clone, Copy)]
struct Grid {
    cp_step: i32,
    progress_scale: i32,
}

#[derive(Clone, Copy)]
struct Budget {
    // Units are five durability points. Extra credit offsets repair overpricing.
    // A state rounds its durability up. Every cost is a multiple of 5, so this keeps
    // each real path and can only raise the progress of a final Groundwork.
    num: i32,
    den: i32,
    grid: Grid,
    base: i32,
    specialists: Specialists,
    extra: i32,
    refund: i32,
}
impl Repair {
    fn cheaper(self, other: Option<Self>) -> Self {
        if let Some(r) = other
            && r.units > 0
            && r.cp * self.units < r.units * self.cp
        {
            return r;
        }
        self
    }
}

#[derive(Clone, Copy)]
struct Credit {
    extra: i32,
    refund: i32,
}

impl Credit {
    // Bound the excess per repair by extra / refund per spent CP.
    fn cover(self, other: Option<Repair>, num: i32, den: i32) -> Self {
        let Some(r) = other else {
            return self;
        };
        let delta = r.units * num - r.cp * den;
        if delta * self.refund > r.cp * self.extra {
            Self {
                extra: delta,
                refund: r.cp,
            }
        } else {
            self
        }
    }
}

impl Budget {
    fn new(sim: &Settings, grid: Grid, specialists: Specialists) -> Self {
        let repairs = Repair::options(sim);
        let mut best = Repair { cp: 100, units: 1 };
        for r in repairs {
            best = best.cheaper(r);
        }
        let (num, den) = policy::price(best.cp, best.units);
        assert!(num >= 0 && den > 0 && grid.cp_step > 0 && grid.progress_scale > 0);
        let mut credit = Credit {
            extra: 0,
            refund: 1,
        };
        for r in repairs {
            credit = credit.cover(r, num, den);
        }
        let Credit { extra, refund } = credit;
        Self {
            num,
            den,
            extra,
            refund,
            grid,
            base: i32::from(sim.base_progress),
            specialists,
        }
    }
    // With m scaled units per cell, store floor((C + phi_i) / m).
    // Subtract floor((cost + phi_i - phi_j) / m) on each edge.
    // The difference is at least floor((C - cost + phi_j) / m),
    // also for signed refunds. Nonnegative phases cover a terminal
    // step that spends the last unit. An integer offset is added later.
    fn cost(self, cp: i32, d: i32, shift: i32) -> i32 {
        (cp * self.den + d * self.num + shift).div_euclid(self.grid.cp_step * self.den)
    }
    fn phase(self, effects: Effects) -> i32 {
        policy::phase(self.num, effects.inner_quiet()).rem_euclid(self.grid.cp_step * self.den)
    }
    #[inline(always)]
    fn demand<N: Number>(self, p: N) -> N {
        let column = self.base * self.grid.progress_scale;
        (p.at_least(0) * 1000 + (column - 1)).quotient(column)
    }

    /// The part of `state` that depends on the effects.
    fn account(self, effects: Effects, phase: i32) -> Account {
        let units = i32::from(effects.manipulation())
            + if effects.trained_perfection_available() || effects.trained_perfection_active() {
                5
            } else {
                1
            };
        Account {
            // Tricks of the Trade restores 20 CP and needs an active Heart and Soul. The search
            // never reads the bound of a state where it is active, but counting it here makes
            // formal verification easier, because the bound is then correct for every state that
            // the simulator can reach.
            heart_cp: 20
                * i32::from(effects.heart_and_soul_available() || effects.heart_and_soul_active()),
            scaled: self.specialists.credit(effects) * self.den + units * self.num + phase,
        }
    }

    #[inline(always)]
    fn layer<N: Number>(self, cp: N, durability: N, account: Account) -> N {
        let extra = ((cp + account.heart_cp) * self.extra).quotient(self.refund);
        let scaled =
            cp * self.den + durability_units(durability) * self.num + extra + account.scaled;
        scaled.quotient(self.grid.cp_step * self.den)
    }

    #[inline(always)]
    fn state(self, s: SimulationState, phase: i32) -> i32 {
        let account = self.account(s.effects, phase);
        self.layer(i32::from(s.cp), i32::from(s.durability), account)
    }
}

#[derive(Clone, Copy)]
struct Account {
    heart_cp: i32,
    scaled: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Specialists {
    Exact,
    Priced {
        heart_and_soul: bool,
        quick_innovation: bool,
    },
}

impl Specialists {
    fn priced(sim: &Settings) -> Option<Self> {
        let initial = Effects::initial(sim);
        let heart_and_soul = initial.heart_and_soul_available();
        let quick_innovation = initial.quick_innovation_available();
        (heart_and_soul || quick_innovation).then_some(Self::Priced {
            heart_and_soul,
            quick_innovation,
        })
    }

    // Add credit for each unused action and charge the same amount on its
    // transition. The extra credit stays nonnegative along every legal suffix.
    fn credit(self, effects: Effects) -> i32 {
        match self {
            Self::Exact => 0,
            Self::Priced { .. } => {
                policy::HEART_PRICE * i32::from(effects.heart_and_soul_available())
                    + policy::INNOVATION_PRICE * i32::from(effects.quick_innovation_available())
            }
        }
    }

    fn charge(self, action: ActionCombo) -> i32 {
        if self == Self::Exact {
            return 0;
        }
        // Backloaded progress clears Quick Innovation without using it.
        // Only the activating action incurs a charge.
        action
            .actions()
            .iter()
            .map(|a| match a {
                Action::HeartAndSoul => policy::HEART_PRICE,
                Action::QuickInnovation => policy::INNOVATION_PRICE,
                _ => 0,
            })
            .sum()
    }
}

impl Relaxation for Specialists {
    type Edge = Edge;
    const NODE_LIMIT: usize = policy::GRAPH_LIMIT;

    fn key(self, mut e: Effects) -> Effects {
        if let Self::Priced {
            heart_and_soul,
            quick_innovation,
        } = self
        {
            e.set_heart_and_soul_available(heart_and_soul);
            e.set_quick_innovation_available(quick_innovation);
        }
        e.set_manipulation(0);
        e.set_trained_perfection_active(false);
        e.set_trained_perfection_available(false);
        e.set_muscle_memory(0);
        if e.great_strides() > 0 {
            e.set_great_strides(3);
        }
        e
    }

    fn edge(self, step: Step, child: NodeId, quality: u16) -> Edge {
        Edge {
            child,
            cp: step.cp + self.charge(step.action),
            progress: step.progress,
            dur: step.dur,
            quality: i32::from(quality),
        }
    }
}

/// Only reachable nodes get a row, in descending order of remaining budget.
#[derive(Clone, Copy, Debug, PartialOrd, Ord, PartialEq, Eq)]
#[repr(transparent)]
struct RowId(u32);

impl From<RowId> for usize {
    fn from(row: RowId) -> Self {
        row.0 as Self
    }
}

#[derive(Clone, Copy, Debug, Default, PartialOrd, Ord, PartialEq, Eq)]
struct Edge {
    child: NodeId,
    cp: i32,
    progress: i32,
    dur: i32,
    quality: i32,
}

type Graph = graph::Graph<Specialists>;

impl Graph {
    fn compile(
        settings: CheckedSettings,
        stop: &AtomicFlag,
        specialists: Specialists,
    ) -> Result<Result<Self, Refusal>, SolverException> {
        let mut graph = match Self::build(specialists, settings, stop) {
            Ok(graph) => graph,
            Err(GraphError::Interrupted) => return Err(SolverException::Interrupted),
            Err(GraphError::TooLarge) => return Ok(Err(Refusal::GraphTooLarge)),
        };
        // A tick is a free edge here.
        let ticks = std::mem::take(&mut graph.tick);
        for (i, (row, child)) in graph.edges.iter_mut().zip(ticks).enumerate() {
            if child != NodeId(i) {
                row.single.push(Edge {
                    child,
                    ..Edge::default()
                });
            }
        }
        Ok(Ok(graph))
    }

    fn phases(&self, budget: Budget) -> Vec<i32> {
        let mut phase = Vec::with_capacity(self.nodes().len());
        for node in self.nodes() {
            phase.push(budget.phase(node.effects));
        }
        phase
    }

    fn required_offset(&self, budget: Budget, phase: &[i32], offset: &[i32], i: usize) -> i32 {
        // Compute one maximum against a fixed row input. A self-edge
        // can only increase it if no positive-delay schedule exists.
        let mut best = offset[i];
        for e in self.edges[i].iter() {
            let NodeId(child) = e.child;
            let lag = budget.cost(e.cp, e.dur, phase[i] - phase[child]);
            best = best.max(offset[child] + 1 - lag);
        }
        best
    }

    fn sweep(&self, budget: Budget, phase: &[i32], offset: &mut [i32]) -> bool {
        let mut changed = false;
        for i in (0..self.edges.len()).rev() {
            let best = self.required_offset(budget, phase, offset, i);
            if best > offset[i] {
                offset[i] = best;
                changed = true;
            }
        }
        changed
    }

    fn offsets(&self, budget: Budget, phase: &[i32]) -> Option<Vec<i32>> {
        let mut offset = vec![0; self.edges.len()];
        // Every edge needs a positive delay. A sweep with no changes
        // certifies all edges at once, including free ticks and refunds.
        for _ in 0..policy::MAX_RELAXATIONS {
            if !self.sweep(budget, phase, &mut offset) {
                return Some(offset);
            }
        }
        None
    }
}
#[derive(Copy, Clone)]
struct Arc {
    start: u16,
    delay: u16,
    child: RowId,
    gain: u16,
    quality: u16,
}

impl Arc {
    // X counts elapsed ticks. At X = -rate this contributes 8 * gain - rate * delay.
    fn progress_term(&self) -> Monomial<1> {
        Monomial::new(8 * i32::from(self.gain), [i32::from(self.delay)])
    }
}

// Every budget layer scans these arcs. Keep all five fields packed.
const _: () = assert!(size_of::<Arc>() == size_of::<RowId>() + 4 * size_of::<u16>());

impl Skyline for Arc {
    type Context = ();

    // Each run has one destination.
    fn same_run(self, other: Self) -> bool {
        self.child == other.child
    }

    // In this relaxation more budget and less remaining demand can only
    // increase the best suffix value. A larger positive gain also preserves
    // the terminal option. The real search must still try the original edges.
    fn covers(self, b: Self, (): ()) -> bool {
        self.delay <= b.delay
            && self.start <= b.start
            && self.gain >= b.gain
            && self.quality >= b.quality
    }
}

fn covers_pair(a: &[Arc; 2], b: &[Arc; 2]) -> bool {
    (a.iter().zip(b)).all(|(a, b)| a.same_run(*b) && a.covers(*b, ()))
}

/// Keep `new` unless a kept pair covers it, and drop the kept pairs that it covers.
fn insert_pair(either: &mut Vec<[Arc; 2]>, new: [Arc; 2]) {
    if !either.iter().any(|old| covers_pair(old, &new)) {
        either.retain(|old| !covers_pair(&new, old));
        either.push(new);
    }
}

struct Row {
    limit: u32,
    arcs: Moves<Arc>,
}
// Nonnegative potentials give a progress bound on EVERY walk, including
// a prefix stopped before a finish.
impl Row {
    fn required_credit(&self, credit: &[i64], slope: i64, current: i64) -> i64 {
        let tick_price = [-slope];
        let mut best = MaxPlus(current);
        for e in self.arcs.iter() {
            let gain = e.progress_term().eval(tick_price, 1);
            best = algebra::relax(best, MaxPlus(credit[usize::from(e.child)]), gain);
        }
        best.0
    }
}

// Once verified, the per-row credits are needed only through the
// root credit and their maximum.
#[derive(Clone, Copy)]
struct ProgressBound {
    rate: i64,
    root: i64,
    max: i64,
}

impl ProgressBound {
    fn sweep(rows: &[Row], credit: &mut [i64], rate: i64) -> bool {
        let mut changed = false;
        for i in (0..rows.len()).rev() {
            let best = rows[i].required_credit(credit, rate, credit[i]);
            if best > credit[i] {
                credit[i] = best;
                changed = true;
            }
        }
        changed
    }

    fn largest(credit: &[i64]) -> i64 {
        let mut best = 0;
        for &v in credit {
            best = v.max(best);
        }
        best
    }

    fn certify(rows: &[Row], step: i32, stop: &AtomicFlag) -> Result<Self, SolverException> {
        let mut rate = policy::PROGRESS_RATE * i64::from(step);
        assert!(rate >= 0);
        let mut credit = vec![0i64; rows.len()];
        // A positive cycle can defeat this price for any number of sweeps.
        // Try successively larger prices, resetting the vertex credits.
        // Every delay is positive, so 8 * u16::MAX covers every arc alone.
        let mut increment = 1;
        loop {
            for _ in 0..policy::MAX_RELAXATIONS {
                if stop.is_set() {
                    return Err(SolverException::Interrupted);
                }
                if !Self::sweep(rows, &mut credit, rate) {
                    // Every arc satisfies 8*gain <= rate*delay + credit[i] - credit[j].
                    return Ok(Self {
                        rate,
                        root: credit[0],
                        max: Self::largest(&credit),
                    });
                }
            }
            rate += increment;
            increment *= 2;
            credit.fill(0);
        }
    }

    fn reach(self, credit: i64, ticks: usize, target: usize) -> usize {
        // Clamp before narrowing. On a 32-bit target the potential itself
        // can be wider than a column index.
        let bound = (credit + self.rate * ticks as i64) / 8;
        bound.min(target as i64) as usize
    }

    fn band(self, h: usize, t: usize, target: usize) -> Strip {
        let past = self.reach(self.root, h - t, target);
        let future = self.reach(self.max, t, target);
        Strip::covering(target - past, future)
    }
}

fn strips(
    rows: &[Row],
    h: usize,
    target: usize,
    step: i32,
    stop: &AtomicFlag,
) -> Result<Vec<Strip>, SolverException> {
    let bound = ProgressBound::certify(rows, step, stop)?;
    Ok((0..=h).map(|t| bound.band(h, t, target)).collect())
}

use wide::u16x8 as Lanes;

/// A cell of the table: whether the craft can finish from a state, and an upper bound on
/// the quality that it can still add. `Scale` converts a cell to quality.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
struct Code(u16);

impl Code {
    const CANNOT_FINISH: Self = Self(0);
    /// The target quality or more.
    const TARGET: Self = Self(u16::MAX);

    #[inline(always)]
    fn max(self, other: Self) -> Self {
        Self(self.0.max(other.0))
    }

    #[cfg(test)]
    fn min(self, other: Self) -> Self {
        Self(self.0.min(other.0))
    }

    /// The code before an action that adds `quality`.
    #[inline(always)]
    fn before(self, quality: u16) -> Self {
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
struct Scale {
    target: u16,
}

impl Scale {
    fn offset(self) -> u16 {
        u16::MAX - self.target
    }

    fn finish(self) -> Code {
        Code(self.offset().max(1))
    }

    /// Return `None` if the craft cannot finish. The code must come from this scale.
    #[inline(always)]
    fn quality(self, code: Code) -> Option<u32> {
        match code {
            Code::CANNOT_FINISH => None,
            // This cannot underflow, because other codes are not below `finish`.
            Code(code) => Some(u32::from(code - self.offset())),
        }
    }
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
fn combine(dst: &mut [Code], src: &[Code], quality: u16) {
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

#[inline(always)]
fn relax_strip(dst: &mut [Code], to: Strip, row: SourceRow<'_>, arc: &Arc, finish: Code) {
    let from = row.strip;
    // Lets the compiler remove the bounds checks below.
    let (dst, src) = (&mut dst[..to.width()], &row.cells[..from.width()]);
    let gain = arc.gain;
    let quality = arc.quality;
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
struct OutcomeRow<'a> {
    window: Window,
    /// The code of the columns before the window.
    prefix: Code,
    cells: &'a [Code],
    quality: u16,
}

impl<'a> OutcomeRow<'a> {
    fn new(to: Strip, row: SourceRow<'a>, arc: &Arc, finish: Code) -> Self {
        Self {
            window: window(to, row.strip, arc.gain),
            prefix: prefix_code(row, arc.quality, finish),
            cells: row.cells,
            quality: arc.quality,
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
fn raise_to_smaller(dst: &mut [[Code; W]], a: &OutcomeRow<'_>, b: &OutcomeRow<'_>) {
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

// A row of a finished layer. The cells that can finish come first, because they need
// less progress. Formal verification of the shortcut in `combine` needs this order.
// Keeping the strip with the cells makes it easier too, because they must match.
#[derive(Clone, Copy)]
struct SourceRow<'a> {
    strip: Strip,
    cells: &'a [Code],
}

// The finished layers that arcs read. Layer t starts at `origins[t]` and has
// one row of `strips[t].width()` cells for each live row.
#[derive(Clone, Copy)]
struct Past<'a> {
    cells: &'a [Code],
    origins: &'a [usize],
    strips: &'a [Strip],
}

impl<'a> Past<'a> {
    #[inline(always)]
    fn row(self, t: usize, row: RowId) -> SourceRow<'a> {
        let strip = self.strips[t];
        let width = strip.width();
        let start = self.origins[t] + usize::from(row) * width;
        SourceRow {
            strip,
            cells: &self.cells[start..start + width],
        }
    }
}

// Only active effects have a row. Keep its address and the corresponding
// budget transformation in a single lookup.
#[derive(Clone, Copy)]
struct Vertex {
    phase: i32,
    offset: i32,
    row: Option<ActiveRow>,
}

/// A row and its limit. Keeping them together makes formal verification easier, because the limit
/// always belongs to this row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveRow {
    id: RowId,
    /// The highest layer that has this row.
    limit: u32,
}

struct Schedule {
    scale: Scale,
    budget: Budget,
    vertices: Vec<Vertex>,
    strips: Vec<Strip>,
}

/// Everything that filling a table needs. The table keeps only the parts that lookups read. This
/// makes formal verification easier, because a table without its rows cannot be filled again.
struct Plan {
    schedule: Schedule,
    rows: Vec<Row>,
    layout: Layout,
}

pub(super) struct Bound {
    graph: Graph,
    table: Table,
}

struct Lookup {
    row: ActiveRow,
    demand: usize,
    earned: u32,
}

// Return `None` if the cell cannot finish.
#[inline]
fn read_cell(
    values: &[Code],
    origin: usize,
    strip: Strip,
    cell: Lookup,
    scale: Scale,
) -> Option<u32> {
    let (lo, width) = (strip.lo(), strip.width());
    let Lookup {
        row,
        demand,
        earned,
    } = cell;
    if demand < lo {
        return Some(u32::from(scale.target));
    }
    if demand - lo >= width {
        return None;
    }
    let code = values[origin + usize::from(row.id) * width + (demand - lo)];
    Some(earned + scale.quality(code)?)
}

struct BudgetSchedule {
    budget: Budget,
    phase: Vec<i32>,
    offset: Vec<i32>,
    root_budget: usize,
}

// Row numbers, time coordinates and reachability limits belong to a
// single build. Arc packing borrows them together.
struct RowIndex {
    budget_schedule: BudgetSchedule,
    hi: Vec<i32>,
    /// The nodes that have a row, in the order of the rows, and the limit of each row.
    active: Vec<(NodeId, u32)>,
    vertices: Vec<Vertex>,
}

enum Packed {
    Inactive,
    Active(Arc),
}

impl RowIndex {
    fn pack(&self, NodeId(i): NodeId, e: &Edge) -> Option<Packed> {
        let NodeId(child) = e.child;
        let budget_schedule = &self.budget_schedule;
        let phase = budget_schedule.phase[i];
        let offset = budget_schedule.offset[i];
        let cost = budget_schedule
            .budget
            .cost(e.cp, e.dur, phase - budget_schedule.phase[child]);
        let start = offset + cost.max(budget_schedule.budget.cost(0, 2, phase));
        if start > self.hi[i] {
            return Some(Packed::Inactive);
        }
        let delay = offset + cost - budget_schedule.offset[child];
        if delay <= 0 || self.hi[i] - delay > self.hi[child] {
            return None;
        }
        // Every budget layer rereads these fields. A grid that cannot
        // be represented must be declined intact.
        Some(Packed::Active(Arc {
            start: u16::try_from(start).ok()?,
            delay: u16::try_from(delay).ok()?,
            child: self.vertices[child].row?.id,
            gain: u16::try_from(budget_schedule.budget.demand(e.progress)).ok()?,
            quality: u16::try_from(e.quality).ok()?,
        }))
    }

    fn singles(&self, node: NodeId, edges: &[Edge]) -> Option<Vec<Arc>> {
        let mut arcs = Vec::new();
        for e in edges {
            if let Packed::Active(arc) = self.pack(node, e)? {
                arcs.push(arc);
            }
        }
        // Group the smaller, packed arcs after removing inactive edges.
        arcs.sort_unstable_by_key(|e| e.child);
        let kept = skyline::remove_covered(&mut arcs, ());
        arcs.truncate(kept);
        arcs.sort_unstable_by_key(|e| e.start);
        Some(arcs)
    }

    fn pairs(&self, node: NodeId, edges: &[[Edge; 2]]) -> Option<Vec<[Arc; 2]>> {
        let mut either: Vec<[Arc; 2]> = Vec::new();
        for [normal, poor] in edges {
            if let (Packed::Active(normal), Packed::Active(poor)) =
                (self.pack(node, normal)?, self.pack(node, poor)?)
            {
                // The outcomes have the same cost, and `Budget::phase` reads only effects.
                debug_assert_eq!(normal.start, poor.start);
                insert_pair(&mut either, [normal, poor]);
            }
        }
        either.sort_unstable_by_key(|[normal, _]| normal.start);
        Some(either)
    }

    fn row(&self, node: NodeId, limit: u32, edges: &Moves<Edge>) -> Option<Row> {
        let arcs = self.singles(node, &edges.single)?;
        let either = self.pairs(node, &edges.either)?;
        Some(Row {
            limit,
            arcs: Moves {
                single: arcs,
                either,
            },
        })
    }

    fn rows(&self, edges: &[Moves<Edge>]) -> Option<Vec<Row>> {
        self.active
            .par_iter()
            .map(|&(node, limit)| self.row(node, limit, &edges[node.0]))
            .collect()
    }
}

impl BudgetSchedule {
    fn active(hi: &[i32]) -> Vec<(NodeId, u32)> {
        let mut active = Vec::new();
        for (i, &ceiling) in hi.iter().enumerate() {
            // The limit of a node without a row is negative.
            if let Ok(limit) = u32::try_from(ceiling) {
                active.push((NodeId(i), limit));
            }
        }
        // Break ties by discovery ID so equal budgets have a unique layout.
        active.sort_unstable_by_key(|&(node, limit)| (Reverse(limit), node));
        active
    }

    fn vertices(&self, active: &[(NodeId, u32)]) -> Option<Vec<Vertex>> {
        let mut vertices = Vec::with_capacity(self.phase.len());
        for i in 0..self.phase.len() {
            vertices.push(Vertex {
                phase: self.phase[i],
                offset: self.offset[i],
                row: None,
            });
        }
        for (j, &(node, limit)) in active.iter().enumerate() {
            vertices[node.0].row = Some(ActiveRow {
                id: RowId(u32::try_from(j).ok()?),
                limit,
            });
        }
        Some(vertices)
    }
}

// Block b stores layers (b - 1) * layers + 1 through b * layers. Each
// stored cell is the maximum over those layers, so it is an upper bound
// for all of them.
struct Blocks {
    layers: NonZeroUsize,
    strips: Vec<Strip>,
    origins: Vec<usize>,
}

impl Blocks {
    fn index(&self, t: usize) -> usize {
        t.div_ceil(self.layers.get())
    }

    // Whether the table stores the exact layers, so that `fill_all` can fill it in place.
    fn store_each_layer(&self) -> bool {
        self.layers == NonZeroUsize::MIN
    }
}

struct Layout {
    states: usize,
    // Number of live rows in each layer.
    live: Vec<usize>,
    // Capacity of each slot of the window that `fill_blocks` uses. Layer t
    // is kept in slot t % window.len(). There is a slot for every delay, so
    // no arc can still read a layer when it is overwritten.
    window: Vec<usize>,
    blocks: Blocks,
}

/// A layout that `Layout::fitting` accepted. The sum of its window and its blocks does not
/// overflow.
#[derive(Clone, Copy)]
struct FittingLayout<'a>(&'a Layout);

impl Layout {
    // At larger budgets the prefix of live rows can only shrink. Each
    // discarded row is inspected once across the whole table.
    fn live(rows: &[Row], t: usize, mut count: usize) -> usize {
        while count != 0 && (rows[count - 1].limit as usize) < t {
            count -= 1;
        }
        count
    }

    fn plan(rows: &[Row], strips: &[Strip], layers: NonZeroUsize) -> Option<Self> {
        let delays = rows
            .iter()
            .flat_map(|row| row.arcs.iter())
            .map(|arc| arc.delay);
        let slots = usize::from(delays.max().unwrap_or(1));
        let mut states = 0usize;
        let mut live = Vec::with_capacity(strips.len());
        let mut window = vec![0usize; slots];
        let mut blocks = Blocks {
            layers,
            strips: Vec::new(),
            origins: vec![0],
        };
        let mut block_rows = Vec::new();
        let mut count = rows.len();
        for (t, &strip) in strips.iter().enumerate() {
            count = Self::live(rows, t, count);
            states = states.checked_add(count)?;
            live.push(count);
            let slot = t % window.len();
            window[slot] = window[slot].max(count.checked_mul(strip.width())?);
            if blocks.index(t) == blocks.strips.len() {
                // The first layer of a block has the most live rows.
                blocks.strips.push(strip);
                block_rows.push(count);
            } else {
                let block = blocks.strips.last_mut()?;
                *block = block.union(strip);
            }
        }
        for (strip, count) in blocks.strips.iter().zip(block_rows) {
            let origin = *blocks.origins.last()?;
            let total = count.checked_mul(strip.width())?;
            blocks.origins.push(origin.checked_add(total)?);
        }
        Some(Self {
            states,
            live,
            window,
            blocks,
        })
    }

    fn stored(&self) -> usize {
        self.blocks.origins[self.blocks.strips.len()]
    }

    // Cells of the largest layer slot.
    fn widest(&self) -> usize {
        self.window.iter().copied().max().unwrap_or(0)
    }

    // Blocks of several layers are allocated together with the window and
    // the layer being filled.
    fn fitting(&self) -> Option<FittingLayout<'_>> {
        let mut cells = self.stored();
        if !self.blocks.store_each_layer() {
            cells = self
                .window
                .iter()
                .copied()
                .fold(cells, usize::saturating_add)
                .saturating_add(self.widest());
        }
        (cells <= policy::TABLE_CELLS).then_some(FittingLayout(self))
    }
}

impl Graph {
    fn budget_schedule(&self, grid: Grid) -> Option<BudgetSchedule> {
        let sim = &self.settings.simulator_settings;
        let budget = Budget::new(sim, grid, self.relaxation);
        let phase = self.phases(budget);
        let capacity = budget.state(SimulationState::new(sim), phase[0]);
        let offset = self.offsets(budget, &phase)?;
        let root_budget = usize::try_from(capacity + offset[0]).ok()?;
        Some(BudgetSchedule {
            budget,
            phase,
            offset,
            root_budget,
        })
    }

    fn limits(&self, budget_schedule: &BudgetSchedule) -> Vec<i32> {
        let budget = budget_schedule.budget;
        let offset = &budget_schedule.offset;
        let phase = &budget_schedule.phase;
        let h = budget_schedule.root_budget;
        let mut hi = vec![-1; self.edges.len()];
        let mut heap = std::collections::BinaryHeap::new();
        hi[0] = h as i32;
        heap.push((hi[0], NodeId(0)));
        // Largest effective budget reachable at each projected effect. Each
        // reduced cost is positive, so the first maximal pop is definitive.
        while let Some((t, NodeId(i))) = heap.pop() {
            if t != hi[i] || t < offset[i] + budget.cost(0, 2, phase[i]) {
                continue;
            }
            for e in self.edges[i].iter() {
                let NodeId(child) = e.child;
                let y = t - offset[i] - budget.cost(e.cp, e.dur, phase[i] - phase[child]);
                let next = y + offset[child];
                if y >= 0 && next > hi[child] {
                    debug_assert!(next < t);
                    hi[child] = next;
                    heap.push((next, e.child));
                }
            }
        }
        hi
    }

    fn reindex(&self, grid: Grid) -> Option<RowIndex> {
        let budget_schedule = self.budget_schedule(grid)?;
        let hi = self.limits(&budget_schedule);
        let active = BudgetSchedule::active(&hi);
        let vertices = budget_schedule.vertices(&active)?;
        // All delays are positive, so the root is the unique maximal row.
        debug_assert!(matches!(
            vertices[0].row,
            Some(ActiveRow { id: RowId(0), .. })
        ));
        Some(RowIndex {
            budget_schedule,
            hi,
            active,
            vertices,
        })
    }

    // All grids reuse the same effects and simulator transitions. Each grid
    // must establish positive delays and fresh storage bounds before filling.
    fn plan(
        &self,
        grid: Grid,
        stop: &AtomicFlag,
    ) -> Result<Result<Plan, Refusal>, SolverException> {
        let sim = &self.settings.simulator_settings;
        let Some(index) = self.reindex(grid) else {
            return Ok(Err(Refusal::Unrepresentable));
        };
        let Some(rows) = index.rows(&self.edges) else {
            return Ok(Err(Refusal::Unrepresentable));
        };
        let RowIndex {
            budget_schedule:
                BudgetSchedule {
                    budget,
                    root_budget: h,
                    ..
                },
            vertices,
            ..
        } = index;
        let strips = strips(
            &rows,
            h,
            budget.demand(i32::from(sim.max_progress)) as usize,
            grid.cp_step,
            stop,
        )?;
        let Some(layout) = Layout::plan(&rows, &strips, NonZeroUsize::MIN) else {
            return Ok(Err(Refusal::TableTooLarge));
        };
        Ok(Ok(Plan {
            schedule: Schedule {
                scale: Scale {
                    target: sim.max_quality,
                },
                budget,
                vertices,
                strips,
            },
            rows,
            layout,
        }))
    }

    #[cfg(test)]
    fn try_grid(&self, grid: Grid, layers: usize, stop: &AtomicFlag) -> Option<Table> {
        let plan = self.plan(grid, stop).ok()?.ok()?;
        Table::build(plan.with_blocks(layers.try_into().ok()?)?, stop)
            .ok()?
            .ok()
    }

    // Try single layers at every CP step before blocks. Blocks at 1 CP give a
    // tighter bound than single layers at 2 CP, because a block rounds the
    // budget up once per lookup and the CP step rounds it on every arc. They
    // also fill twice as many layers, and trying them first was slower overall
    // in measurements. An `Err` holds the reason for the last table tried.
    fn choose(
        &self,
        progress_scale: i32,
        stop: &AtomicFlag,
    ) -> Result<Result<Table, Refusal>, SolverException> {
        let mut refusal = Refusal::TableTooLarge;
        let mut plans = Vec::with_capacity(policy::QUANTA.len());
        for cp_step in policy::QUANTA {
            let grid = Grid {
                cp_step,
                progress_scale,
            };
            let plan = match self.plan(grid, stop)? {
                Ok(plan) => plan,
                Err(reason) => {
                    refusal = reason;
                    continue;
                }
            };
            match Table::build(plan, stop)? {
                Ok(table) => return Ok(Ok(table)),
                Err((reason, plan)) => {
                    refusal = reason;
                    plans.push(plan);
                }
            }
        }
        for mut plan in plans {
            let largest = policy::BLOCK_CP / plan.schedule.budget.grid.cp_step;
            for layers in (2..=largest as usize).filter_map(NonZeroUsize::new) {
                let Some(planned) = plan.with_blocks(layers) else {
                    refusal = Refusal::TableTooLarge;
                    break;
                };
                match Table::build(planned, stop)? {
                    Ok(table) => return Ok(Ok(table)),
                    Err((reason, refused)) => {
                        refusal = reason;
                        plan = refused;
                    }
                }
            }
        }
        Ok(Err(refusal))
    }

    fn finish(self, table: Table, stats: &mut Statistics) -> Bound {
        stats.bound_states = stats.bound_states.saturating_add(table.states);
        stats.bound_values = stats.bound_values.saturating_add(table.values.len());
        let mut bound = Bound { graph: self, table };
        #[cfg(test)]
        bound.check();
        // Lookups do not follow transitions. Free them before the search.
        bound.graph.edges = Vec::new();
        bound
    }
}

trait ChunkUpdate<T>: Sync {
    fn apply(&self, dst: &mut [Code], row: &T);
}

fn parallel_chunks<T: Sync>(
    dst: &mut [Code],
    width: usize,
    rows: &[T],
    update: impl ChunkUpdate<T>,
) {
    dst.par_chunks_mut(width)
        .zip(rows.par_iter())
        .with_min_len(policy::ROW_GRAIN)
        .for_each(|(part, row)| update.apply(part, row));
}

#[derive(Clone, Copy)]
struct FillLayer<'a> {
    past: Past<'a>,
    t: usize,
    finish: Code,
}

impl FillLayer<'_> {
    // Read only the completed layers. The caller has handed this task
    // exclusive access to one destination row, which starts at `CANNOT_FINISH`.
    #[inline(always)]
    fn fill_row(self, dst: &mut [Code], arcs: &[Arc]) {
        let Self { past, t, finish } = self;
        let to = past.strips[t];
        let mut i = 0;
        while i < arcs.len() {
            let a = &arcs[i];
            if a.start as usize > t {
                return;
            }
            let prev = t - a.delay as usize;
            relax_strip(dst, to, past.row(prev, a.child), a, finish);
            i += 1;
        }
    }

    // Raise each cell to the smaller of the two outcomes of each touch that Poor can hit.
    #[cold]
    #[inline(never)]
    fn fill_either(self, dst: &mut [Code], touches: &[[Arc; 2]]) {
        let Self { past, t, finish } = self;
        let to = past.strips[t];
        let (blocks, tail) = dst.as_chunks_mut::<W>();
        debug_assert!(tail.is_empty() && blocks.len() * W == to.width());
        for touch in touches {
            if usize::from(touch[0].start) > t {
                return;
            }
            let [normal, poor] = touch.each_ref().map(|arc| {
                let row = past.row(t - usize::from(arc.delay), arc.child);
                OutcomeRow::new(to, row, arc, finish)
            });
            raise_to_smaller(blocks, &normal, &poor);
        }
    }
}

impl ChunkUpdate<Row> for FillLayer<'_> {
    fn apply(&self, dst: &mut [Code], row: &Row) {
        self.fill_row(dst, &row.arcs.single);
        // This is empty in normal mode.
        if !row.arcs.either.is_empty() {
            self.fill_either(dst, &row.arcs.either);
        }
    }
}

impl Plan {
    // Divide the layers into blocks of `layers`.
    fn with_blocks(mut self, layers: NonZeroUsize) -> Option<Self> {
        self.layout = Layout::plan(&self.rows, &self.schedule.strips, layers)?;
        Some(self)
    }

    // Fill layer t from `cells`, in which each layer starts at its origin.
    fn fill_layer(&self, cells: &[Code], origins: &[usize], layer: &mut [Code], t: usize) {
        let Schedule { strips, scale, .. } = &self.schedule;
        let past = Past {
            cells,
            origins,
            strips,
        };
        let finish = scale.finish();
        let width = strips[t].width();
        parallel_chunks(layer, width, &self.rows, FillLayer { past, t, finish });
    }

    fn store(&self, blocks: &Blocks, values: &mut [Code], layer: &[Code], t: usize) {
        let Blocks {
            strips, origins, ..
        } = blocks;
        let b = blocks.index(t);
        let strip = self.schedule.strips[t];
        let skip = strip.lo() - strips[b].lo();
        let block = &mut values[origins[b]..origins[b + 1]];
        block
            .par_chunks_mut(strips[b].width())
            .zip(layer.par_chunks(strip.width()))
            .with_min_len(policy::ROW_GRAIN)
            .for_each(|(dst, src)| {
                combine(&mut dst[skip..], src, 0);
            });
    }

    // Keep recent layers in a window, and store each finished layer in its
    // block before its slot is reused.
    fn fill_blocks(
        &self,
        FittingLayout(layout): FittingLayout<'_>,
        stop: &AtomicFlag,
        values: &mut [Code],
    ) -> Result<Result<(), Refusal>, SolverException> {
        let strips = &self.schedule.strips;
        let slots = &layout.window;
        let mut starts = vec![0usize];
        for &cells in slots {
            starts.push(starts[starts.len() - 1] + cells);
        }
        let origins: Vec<usize> = (0..strips.len()).map(|t| starts[t % slots.len()]).collect();
        let mut window = Vec::new();
        let mut layer = Vec::new();
        if window.try_reserve_exact(starts[slots.len()]).is_err()
            || layer.try_reserve_exact(layout.widest()).is_err()
        {
            return Ok(Err(Refusal::OutOfMemory));
        }
        window.resize(starts[slots.len()], Code::CANNOT_FINISH);
        for t in 0..strips.len() {
            if stop.is_set() {
                return Err(SolverException::Interrupted);
            }
            layer.clear();
            layer.resize(layout.live[t] * strips[t].width(), Code::CANNOT_FINISH);
            self.fill_layer(&window, &origins, &mut layer, t);
            self.store(&layout.blocks, values, &layer, t);
            window[origins[t]..][..layer.len()].copy_from_slice(&layer);
        }
        Ok(Ok(()))
    }

    fn fill_all(&self, stop: &AtomicFlag, values: &mut [Code]) -> Result<(), SolverException> {
        let origins = &self.layout.blocks.origins;
        for t in 0..self.schedule.strips.len() {
            if stop.is_set() {
                return Err(SolverException::Interrupted);
            }
            let (past, rest) = values.split_at_mut(origins[t]);
            let layer = &mut rest[..origins[t + 1] - origins[t]];
            self.fill_layer(past, origins, layer, t);
        }
        Ok(())
    }

    fn fill(&self, stop: &AtomicFlag) -> Result<Result<Vec<Code>, Refusal>, SolverException> {
        if stop.is_set() {
            return Err(SolverException::Interrupted);
        }
        let Some(layout) = self.layout.fitting() else {
            return Ok(Err(Refusal::TableTooLarge));
        };
        let len = self.layout.stored();
        let mut values = Vec::new();
        if values.try_reserve_exact(len).is_err() {
            return Ok(Err(Refusal::OutOfMemory));
        }
        values.resize(len, Code::CANNOT_FINISH);
        if self.layout.blocks.store_each_layer() {
            self.fill_all(stop, &mut values)?;
        } else if let Err(reason) = self.fill_blocks(layout, stop, &mut values)? {
            return Ok(Err(reason));
        }
        Ok(Ok(values))
    }
}

// A filled table. Only `build` creates one, so the cells always have the layout
// of the schedule.
struct Table {
    schedule: Schedule,
    states: usize,
    blocks: Blocks,
    values: Vec<Code>,
}

impl Table {
    // Return the plan with the reason if it is refused, so that the caller
    // can try another layout.
    fn build(
        plan: Plan,
        stop: &AtomicFlag,
    ) -> Result<Result<Self, (Refusal, Plan)>, SolverException> {
        Ok(match plan.fill(stop)? {
            Ok(values) => Ok(Self {
                schedule: plan.schedule,
                states: plan.layout.states,
                blocks: plan.layout.blocks,
                values,
            }),
            Err(reason) => Err((reason, plan)),
        })
    }

    #[inline]
    fn read(&self, t: usize, cell: Lookup) -> Option<u32> {
        let Self {
            schedule, blocks, ..
        } = self;
        let b = blocks.index(t);
        // Outside its own strip a layer has a known answer. Another layer
        // of the block may hold a value there that does not cover this one.
        let strip = if schedule.strips[t].contains(cell.demand) {
            blocks.strips[b]
        } else {
            schedule.strips[t]
        };
        read_cell(&self.values, blocks.origins[b], strip, cell, schedule.scale)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Place {
    row: ActiveRow,
    phase: i32,
    offset: i32,
}

/// What the table needs besides the states after an action.
pub(in crate::tropical) struct Frozen<'a> {
    bound: &'a Bound,
    place: Place,
    account: Account,
    /// The progress that a state without progress needs besides the bonus of Muscle Memory.
    progress_needed: i32,
}

impl Bound {
    /// Return `None` if the table has no row for `effects`.
    pub(super) fn freeze(&self, effects: Effects) -> Option<Frozen<'_>> {
        let g = &self.graph;
        let place = self.locate(Node {
            effects,
            after_poor: false,
        })?;
        Some(Frozen {
            bound: self,
            place,
            account: self.table.schedule.budget.account(effects, place.phase),
            progress_needed: i32::from(g.settings.max_progress())
                - i32::from(g.muscle_memory(effects)),
        })
    }
}

impl FrozenBound for Frozen<'_> {
    const FINISHED: Finished = Finished::Keep;

    /// The unit is one point of quality. This is -1 if a state cannot finish.
    #[inline(always)]
    fn upper(&self, states: StatesAfter) -> i32x8 {
        let budget = self.bound.table.schedule.budget;
        let t = budget.layer(states.cp.at_least(0), states.durability, self.account)
            + self.place.offset;
        let demand = budget.demand(i32x8::splat(self.progress_needed) - states.progress);
        let (t, demand) = (t.to_array(), demand.to_array());
        let mut upper = [-1; StateBlock::LEN];
        for (i, earned) in states.quality.to_array().into_iter().enumerate() {
            let cell = Lookup {
                row: self.place.row,
                demand: demand[i] as usize,
                earned: earned as u32,
            };
            if let Some(value) = self.bound.lookup(t[i] as usize, cell) {
                upper[i] = value as i32;
            }
        }
        i32x8::new(upper)
    }
}

impl Bound {
    #[cfg(test)]
    pub(super) fn build(query: &Query<'_>, stats: &mut Statistics) -> Option<Self> {
        Self::construct(query.settings(), query.stop(), stats)
            .ok()?
            .ok()
    }

    pub(super) fn construct(
        settings: CheckedSettings,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Result<Self, Refusal>, SolverException> {
        let priced = Specialists::priced(&settings.simulator_settings);
        // In measurements, wider columns cost more labels than pricing did.
        let exact_widths = if priced.is_some() {
            1
        } else {
            policy::WIDTHS.len()
        };
        let choices = [
            (Some(Specialists::Exact), &policy::WIDTHS[..exact_widths]),
            (priced, &policy::WIDTHS[..]),
        ];
        let mut refusal = Refusal::TableTooLarge;
        for (specialists, widths) in choices {
            let Some(specialists) = specialists else {
                continue;
            };
            let graph = match Graph::compile(settings, stop, specialists)? {
                Ok(graph) => graph,
                Err(reason) => {
                    refusal = reason;
                    continue;
                }
            };
            for &width in widths {
                match graph.choose(width, stop)? {
                    Ok(table) => return Ok(Ok(graph.finish(table, stats))),
                    Err(reason) => refusal = reason,
                }
            }
        }
        Ok(Err(refusal))
    }

    #[cfg(test)]
    pub(super) fn coarse(
        query: &Query<'_>,
        progress_scale: i32,
        stats: &mut Statistics,
    ) -> Option<Self> {
        let graph = Graph::compile(query.settings(), query.stop(), Specialists::Exact)
            .ok()?
            .ok()?;
        let table = graph.try_grid(
            Grid {
                cp_step: 2,
                progress_scale,
            },
            1,
            query.stop(),
        )?;
        Some(graph.finish(table, stats))
    }

    /// Return `None` if the state cannot finish.
    pub(super) fn upper(&self, s: SimulationState) -> Option<u32> {
        let (normal, poor) = WorstCase::split(s);
        let bound = self.upper_in(s, normal)?;
        match poor {
            Some(poor) => Some(bound.min(self.upper_in(s, poor)?)),
            None => Some(bound),
        }
    }

    // `case` must be one of the cases of `s`.
    fn upper_in(&self, s: SimulationState, case: WorstCase) -> Option<u32> {
        match self.locate(case.node(s.effects)) {
            Some(place) => self.upper_at(place, s, case.earned()),
            None => Some(u32::from(self.table.schedule.scale.target)),
        }
    }

    fn locate(&self, node: Node) -> Option<Place> {
        let NodeId(i) = self.graph.find(node)?;
        let Vertex { row, phase, offset } = self.table.schedule.vertices[i];
        Some(Place {
            row: row?,
            phase,
            offset,
        })
    }

    #[inline]
    pub(super) fn upper_at(&self, place: Place, s: SimulationState, earned: u32) -> Option<u32> {
        let g = &self.graph;
        let budget = self.table.schedule.budget;
        let t = (budget.state(s, place.phase) + place.offset) as usize;
        let need = i32::from(g.settings.max_progress())
            - i32::from(s.progress)
            - i32::from(g.muscle_memory(s.effects));
        let cell = Lookup {
            row: place.row,
            demand: budget.demand(need) as usize,
            earned,
        };
        self.lookup(t, cell)
    }

    #[inline]
    fn lookup(&self, t: usize, cell: Lookup) -> Option<u32> {
        let schedule = &self.table.schedule;
        if (cell.row.limit as usize) < t {
            return Some(u32::from(schedule.scale.target));
        }
        self.table.read(t, cell)
    }

    #[cfg(test)]
    fn check(&self) {
        let Table {
            schedule,
            blocks,
            values,
            ..
        } = &self.table;
        // The recurrence can be read back only when each layer is stored.
        if !blocks.store_each_layer() {
            return;
        }
        let origins = &blocks.origins;
        let finish = schedule.scale.finish();
        let stride = values.len().div_ceil(200000).max(1);
        let g = &self.graph;
        // The node of each row.
        let mut nodes = vec![0; schedule.vertices.len()];
        for (i, vertex) in schedule.vertices.iter().enumerate() {
            if let Some(row) = vertex.row {
                nodes[usize::from(row.id)] = i;
            }
        }
        for slot in (0..values.len()).step_by(stride) {
            let t = origins.partition_point(|&v| v <= slot) - 1;
            let k = slot - origins[t];
            let row = schedule.strips[t];
            let j = k / row.width();
            let p = k % row.width() + row.lo();
            let i = nodes[j];
            let v = schedule.vertices[i];
            let y = t as i32 - v.offset;
            let mut best = Code::CANNOT_FINISH;
            if y >= schedule.budget.cost(0, 2, v.phase) {
                let value = |e: &Edge| {
                    let NodeId(child) = e.child;
                    let cost =
                        schedule
                            .budget
                            .cost(e.cp, e.dur, v.phase - schedule.vertices[child].phase);
                    if y < cost {
                        return Code::CANNOT_FINISH;
                    }
                    let next = (y - cost + schedule.vertices[child].offset) as usize;
                    let r = schedule.budget.demand(e.progress) as usize;
                    let row = schedule.strips[next];
                    let idx = p.saturating_sub(r);
                    if idx < row.lo() {
                        return Code::TARGET;
                    }
                    if idx - row.lo() >= row.width() {
                        return Code::CANNOT_FINISH;
                    }
                    let pos = origins[next]
                        + usize::from(schedule.vertices[child].row.unwrap().id) * row.width()
                        + idx
                        - row.lo();
                    assert!(next < t && pos < origins[next + 1]);
                    let mut child = values[pos];
                    if p <= r && e.progress > 0 {
                        child = child.max(finish);
                    }
                    child.before(e.quality as u16)
                };
                for e in &g.edges[i].single {
                    best = best.max(value(e));
                }
                for [normal, poor] in &g.edges[i].either {
                    best = best.max(value(normal).min(value(poor)));
                }
            }
            assert_eq!(values[slot], best, "{t} {i} {y} {p}");
        }
    }
}

#[cfg(test)]
mod tests;
