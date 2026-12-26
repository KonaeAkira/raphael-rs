//! An upper bound for every finishing suffix, over all lengths.
//! A discrete budget pools CP and durability. Progress is rounded to a grid.
//! If no grid fits, the proof can use the requested cap as a constant upper bound.
mod reach;
mod strip;

use super::policy;
use crate::actions::ActionCombo;
#[cfg(test)]
use crate::tropical::Query;
use crate::tropical::bound_table::{Finished, FrozenBound};
use crate::tropical::graph::{
    self, GraphError, Moves, Node, NodeId, Outcome, Relaxation, Step, WorstCase,
};
use crate::tropical::number::{Number, durability_units};
use crate::tropical::repair::Repair;
use crate::tropical::skyline::{self, Skyline};
use crate::tropical::state_block::{StateBlock, StatesAfter};
use crate::tropical::{CheckedSettings, Statistics};
use crate::utils::ScopedTimer;
use crate::{AtomicFlag, SolverException};
use raphael_sim::*;
use rayon::prelude::*;
use std::cmp::Reverse;
use std::num::{NonZeroU16, NonZeroUsize};
use std::ops::Range;
use strip::Strip;
use wide::i32x8;

const W: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// More effect states than the limit.
    GraphTooLarge,
    /// More than `TABLE_CELLS` cells.
    TableTooLarge,
    OutOfMemory,
    /// A value does not fit its packed type, or no offsets were found that
    /// make every delay positive.
    Unrepresentable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableError {
    Interrupted,
    NoSolution,
    Refused(Refusal),
}

impl TableError {
    fn refusal(self) -> Result<Refusal, SolverException> {
        match self {
            Self::Interrupted => Err(SolverException::Interrupted),
            Self::NoSolution => Err(SolverException::NoSolution),
            Self::Refused(refusal) => Ok(refusal),
        }
    }
}

impl From<Refusal> for TableError {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<GraphError> for TableError {
    fn from(error: GraphError) -> Self {
        match error {
            GraphError::Interrupted => Self::Interrupted,
            GraphError::TooLarge => Self::Refused(Refusal::GraphTooLarge),
        }
    }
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
        let mut best = Repair {
            cp: 100,
            units: 1,
            slow: 0,
        };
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

    fn key(self, mut e: Effects) -> Effects {
        if let Self::Priced {
            heart_and_soul,
            quick_innovation,
        } = self
        {
            e.set_heart_and_soul_available(heart_and_soul);
            e.set_quick_innovation_available(quick_innovation);
        }
        e
    }

    fn edge(self, step: Step, outcome: Outcome<NodeId>) -> Edge {
        Edge {
            child: outcome.child,
            cp: step.cp + self.charge(step.action),
            progress: step.progress,
            dur: step.dur,
            quality: i32::from(outcome.quality),
        }
    }
}

/// Only reachable nodes get a row, in descending order of remaining budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
struct RowId(u32);

/// A row in the order in which a layer is filled. The table stores the rows in the order of
/// `RowId`. The fill is faster in this order, and lookups in the search are faster in that one.
#[derive(Clone, Copy, Debug, PartialOrd, Ord, PartialEq, Eq)]
#[repr(transparent)]
struct FillRow(u32);

impl From<FillRow> for usize {
    fn from(row: FillRow) -> Self {
        row.0 as Self
    }
}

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

// The sweeps read every edge many times. In measurements on 64-bit targets they took twice as
// long with a `NodeId`, which makes this 16 bytes.
#[derive(Clone, Copy)]
struct EdgeCost {
    child: u32,
    /// The budget layers that the edge uses, before the offsets of its two nodes.
    layers: i32,
}

/// The costs of the edges of node `i` are `costs[origins[i]..origins[i + 1]]`.
struct EdgeCosts {
    costs: Vec<EdgeCost>,
    origins: Vec<usize>,
}

type Nodes = graph::Nodes<Specialists>;

struct Graph {
    nodes: Nodes,
    edges: Vec<Moves<Edge>>,
}

impl Graph {
    fn compile(
        settings: CheckedSettings,
        stop: &AtomicFlag,
        specialists: Specialists,
        node_limit: usize,
    ) -> Result<Self, TableError> {
        let graph::Graph {
            nodes,
            mut edges,
            tick,
        } = graph::Graph::build(specialists, settings, node_limit, stop)?;
        for (i, (row, child)) in edges.iter_mut().zip(tick).enumerate() {
            if child != NodeId(i) {
                row.single.push(Edge {
                    child,
                    ..Edge::default()
                });
            }
        }
        Ok(Self { nodes, edges })
    }

    fn phases(&self, budget: Budget) -> Vec<i32> {
        let mut phase = Vec::with_capacity(self.nodes.by_id().len());
        for node in self.nodes.by_id() {
            phase.push(budget.phase(node.effects));
        }
        phase
    }

    fn edge_costs(&self, budget: Budget, phase: &[i32]) -> Option<EdgeCosts> {
        let mut costs = Vec::with_capacity(self.edges.iter().map(|e| e.iter().count()).sum());
        let mut origins = vec![0];
        for (i, edges) in self.edges.iter().enumerate() {
            for e in edges.iter() {
                let NodeId(child) = e.child;
                costs.push(EdgeCost {
                    child: u32::try_from(child).ok()?,
                    layers: budget.cost(e.cp, e.dur, phase[i] - phase[child]),
                });
            }
            origins.push(costs.len());
        }
        Some(EdgeCosts { costs, origins })
    }
}

impl EdgeCosts {
    fn node_count(&self) -> usize {
        self.origins.len() - 1
    }

    fn of(&self, NodeId(i): NodeId) -> &[EdgeCost] {
        &self.costs[self.origins[i]..self.origins[i + 1]]
    }

    fn required_offset(&self, offset: &[i32], i: usize) -> i32 {
        // Compute one maximum against a fixed row input. A self-edge
        // can only increase it if no positive-delay schedule exists.
        let mut best = offset[i];
        for e in self.of(NodeId(i)) {
            best = best.max(offset[e.child as usize] + 1 - e.layers);
        }
        best
    }

    fn sweep(&self, offset: &mut [i32]) -> bool {
        let mut changed = false;
        for i in (0..self.node_count()).rev() {
            let best = self.required_offset(offset, i);
            if best > offset[i] {
                offset[i] = best;
                changed = true;
            }
        }
        changed
    }

    fn offsets(&self) -> Option<Vec<i32>> {
        let mut offset = vec![0; self.node_count()];
        // Every edge needs a positive delay. A sweep with no changes
        // certifies all edges at once, including free ticks and refunds.
        for _ in 0..policy::MAX_RELAXATIONS {
            if !self.sweep(&mut offset) {
                return Some(offset);
            }
        }
        None
    }
}
#[derive(Copy, Clone)]
struct Arc {
    /// The least budget layer with this arc. It is at least `delay`.
    start: u16,
    /// Formal verification needs a positive delay, so that a layer reads only earlier layers.
    delay: NonZeroU16,
    child: FillRow,
    added: Added,
}

// Every budget layer scans these arcs. Keep all fields packed.
const _: () = assert!(size_of::<Arc>() == size_of::<FillRow>() + 4 * size_of::<u16>());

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
            && self.added.gain >= b.added.gain
            && self.added.quality >= b.added.quality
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

/// `reach` merges rows with the same group. Rows with another offset or phase convert CP and
/// durability to budget differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Group {
    effects: Effects,
    offset: i32,
    phase: i32,
}

impl Group {
    fn new(effects: Effects, offset: i32, phase: i32) -> Self {
        Self {
            effects: effects
                .strip_quality_effects()
                .with_special_quality_state(SpecialQualityState::Normal),
            offset,
            phase,
        }
    }
}

struct Row {
    limit: u32,
    group: Group,
    arcs: Moves<Arc>,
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

#[derive(Clone, Copy)]
struct Added {
    /// In progress columns.
    gain: u16,
    quality: u16,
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
fn relax_strip(dst: &mut [Code], to: Strip, row: SourceRow<'_>, added: Added, finish: Code) {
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
struct OutcomeRow<'a> {
    window: Window,
    /// The code of the columns before the window.
    prefix: Code,
    cells: &'a [Code],
    quality: u16,
}

impl<'a> OutcomeRow<'a> {
    fn new(to: Strip, row: SourceRow<'a>, added: Added, finish: Code) -> Self {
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
    rows: Rows,
    sizes: LayerSizes,
    blocks: Blocks,
}

struct Rows {
    /// Indexed by `FillRow`.
    filled: Vec<Row>,
    /// Indexed by `RowId`. The first one is the root. The limits of these rows never increase.
    by_id: Vec<FillRow>,
}

/// A plan whose table has at most `TABLE_CELLS` cells. Only `Plan::fitting` creates one.
struct FittingPlan(Plan);

impl Plan {
    // All grids reuse the same effects and simulator transitions. Each grid
    // must establish positive delays and fresh storage bounds before filling.
    fn for_graph(graph: &Graph, grid: Grid, stop: &AtomicFlag) -> Result<Self, TableError> {
        let sim = &graph.nodes.settings.simulator_settings;
        let (budget, vertices, rows) = graph.pack_rows(grid).ok_or(Refusal::Unrepresentable)?;
        let target = budget.demand(i32::from(sim.max_progress)) as usize;
        let strips = reach::strips(&rows, target, stop)?;
        let schedule = Schedule {
            scale: Scale {
                target: sim.max_quality,
            },
            budget,
            vertices,
            strips,
        };
        Self::new(schedule, rows).ok_or(TableError::Refused(Refusal::TableTooLarge))
    }

    fn new(schedule: Schedule, rows: Rows) -> Option<Self> {
        let sizes = LayerSizes::new(&rows, &schedule.strips)?;
        let blocks = Blocks::new(&schedule.strips, &sizes, NonZeroUsize::MIN)?;
        Some(Self {
            schedule,
            rows,
            sizes,
            blocks,
        })
    }

    #[cfg(test)]
    fn with_strip(mut self, strip: Strip) -> Option<Self> {
        self.schedule.strips.fill(strip);
        Self::new(self.schedule, self.rows)
    }

    fn with_blocks(mut self, layers: NonZeroUsize) -> Option<Self> {
        self.blocks = Blocks::new(&self.schedule.strips, &self.sizes, layers)?;
        Some(self)
    }

    // The size that decides whether to fill this table. It does not count all memory of the buffers
    // of `fill_layers`: a higher count would refuse tables that fit in memory.
    fn cells(&self) -> usize {
        let stored = self.blocks.stored_cells();
        if self.blocks.store_each_layer() {
            stored
        } else {
            stored.saturating_add(self.sizes.max_recent_live_cells)
        }
    }

    fn fitting(self) -> Result<FittingPlan, Box<Self>> {
        if self.cells() <= policy::TABLE_CELLS {
            Ok(FittingPlan(self))
        } else {
            Err(Box::new(self))
        }
    }
}

impl FittingPlan {
    fn into_plan(self) -> Plan {
        self.0
    }

    /// The cells of each row times its arcs, added up over all layers. Filling the table updates a
    /// cell at most once for each arc. This does not count the copies that `store` makes.
    fn work(&self) -> u64 {
        let Self(plan) = self;
        // The cells of a row in all layers up to each limit.
        let mut cells = Vec::with_capacity(plan.schedule.strips.len());
        let mut sum = 0;
        for strip in &plan.schedule.strips {
            sum += strip.width() as u64;
            cells.push(sum);
        }
        (plan.rows.filled.iter())
            .map(|row| row.arcs.iter().count() as u64 * cells[row.limit as usize])
            .sum()
    }
}

/// The reason for each graph and table that was refused before the accepted one.
#[derive(Debug, Default)]
pub(super) struct Refusals(Vec<Refusal>);

impl Refusals {
    #[cfg(test)]
    pub(super) fn table_too_large() -> Self {
        Self(vec![Refusal::TableTooLarge])
    }

    /// Whether a better table may fit once other memory is free.
    pub(super) fn out_of_memory(&self) -> bool {
        self.0.contains(&Refusal::OutOfMemory)
    }
}

struct Selection<T> {
    accepted: Option<(Nodes, T)>,
    refusals: Refusals,
}

/// The first table that fits, before it is filled.
pub(in crate::tropical) struct PlannedBound {
    settings: CheckedSettings,
    first: Selection<FittingPlan>,
    work: Option<u64>,
}

impl PlannedBound {
    pub(in crate::tropical) fn new(
        settings: CheckedSettings,
        stop: &AtomicFlag,
    ) -> Result<Self, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Pooled Bound / Plan");
        let first = select(settings, stop, Ok)?;
        let accepted = first.accepted.as_ref();
        let work = accepted.map(|(_, plan)| plan.work());
        Ok(Self {
            settings,
            first,
            work,
        })
    }

    pub(super) fn settings(&self) -> CheckedSettings {
        self.settings
    }

    /// See `FittingPlan::work`. Return `None` if no table fits.
    pub(in crate::tropical) fn work(&self) -> Option<u64> {
        self.work
    }

    pub(in crate::tropical) fn ran_out_of_memory(&self) -> bool {
        self.first.refusals.out_of_memory()
    }

    #[cfg(test)]
    pub(in crate::tropical) fn without_memory(mut self) -> Self {
        self.first.refusals.0.push(Refusal::OutOfMemory);
        self
    }

    pub(super) fn build(
        self,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<(Option<Bound>, Refusals), SolverException> {
        let Selection { accepted, refusals } = self.first;
        let Some((nodes, plan)) = accepted else {
            return Ok((None, refusals));
        };
        let error = match Table::build(plan, stop) {
            Ok(table) => return Ok((Some(Bound::new(nodes, table, stats)), refusals)),
            Err((error, _)) => error,
        };
        error.refusal()?;
        // There was not enough memory for this table. Fill the first one for which there is. This
        // compiles the graphs again.
        drop(nodes);
        let Selection { accepted, refusals } =
            select(self.settings, stop, |plan| Table::build(plan, stop))?;
        let bound = accepted.map(|(nodes, table)| Bound::new(nodes, table, stats));
        Ok((bound, refusals))
    }
}

pub(super) struct Bound {
    nodes: Nodes,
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
struct RowIndex<'a> {
    graph: &'a Graph,
    budget_schedule: BudgetSchedule,
    hi: Vec<i32>,
    /// The node and the limit of each `FillRow`.
    filled: Vec<(NodeId, u32)>,
    /// Indexed by `RowId`.
    by_id: Vec<FillRow>,
    vertices: Vec<Vertex>,
}

enum Packed {
    Inactive,
    Active(Arc),
}

impl RowIndex<'_> {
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
        if self.hi[i] - delay > self.hi[child] {
            return None;
        }
        // Every budget layer rereads these fields. A grid that cannot
        // be represented must be declined intact.
        Some(Packed::Active(Arc {
            start: u16::try_from(start).ok()?,
            delay: NonZeroU16::new(u16::try_from(delay).ok()?)?,
            child: self.by_id[usize::from(self.vertices[child].row?.id)],
            added: Added {
                gain: u16::try_from(budget_schedule.budget.demand(e.progress)).ok()?,
                quality: u16::try_from(e.quality).ok()?,
            },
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

    fn row(&self, node: NodeId, limit: u32) -> Option<Row> {
        let NodeId(i) = node;
        let edges = &self.graph.edges[i];
        let arcs = self.singles(node, &edges.single)?;
        let either = self.pairs(node, &edges.either)?;
        let BudgetSchedule { offset, phase, .. } = &self.budget_schedule;
        Some(Row {
            limit,
            group: Group::new(self.graph.nodes.by_id()[i].effects, offset[i], phase[i]),
            arcs: Moves {
                single: arcs,
                either,
            },
        })
    }

    fn rows(&self) -> Option<Vec<Row>> {
        self.filled
            .par_iter()
            .map(|&(node, limit)| self.row(node, limit))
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
    fn new(strips: &[Strip], sizes: &LayerSizes, layers: NonZeroUsize) -> Option<Self> {
        debug_assert_eq!(strips.len(), sizes.live.len());
        let mut blocks = Self {
            layers,
            strips: Vec::new(),
            origins: vec![0],
        };
        let mut block_rows = Vec::new();
        for (t, (&strip, &count)) in strips.iter().zip(&sizes.live).enumerate() {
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
        Some(blocks)
    }

    fn stored_cells(&self) -> usize {
        self.origins[self.strips.len()]
    }

    fn index(&self, t: usize) -> usize {
        t.div_ceil(self.layers.get())
    }

    // Whether the table stores the exact layers.
    fn store_each_layer(&self) -> bool {
        self.layers == NonZeroUsize::MIN
    }
}

struct LayerSizes {
    states: usize,
    // Number of live rows in each layer.
    live: Vec<usize>,
    longest_delay: NonZeroUsize,
    max_recent_live_cells: usize,
}

impl LayerSizes {
    // At larger budgets the prefix of live rows can only shrink. Each
    // discarded row is inspected once across the whole table.
    fn live(rows: &Rows, t: usize, mut count: usize) -> usize {
        let limit = |i: usize| rows.filled[usize::from(rows.by_id[i])].limit;
        while count != 0 && (limit(count - 1) as usize) < t {
            count -= 1;
        }
        count
    }

    fn new(rows: &Rows, strips: &[Strip]) -> Option<Self> {
        let delays = rows
            .filled
            .iter()
            .flat_map(|row| row.arcs.iter())
            .map(|arc| arc.delay);
        let longest_delay = NonZeroUsize::from(delays.max().unwrap_or(NonZeroU16::MIN));
        let mut states = 0usize;
        let mut live = Vec::with_capacity(strips.len());
        let mut widest_by_remainder = vec![0usize; longest_delay.get()];
        let mut count = rows.by_id.len();
        for (t, strip) in strips.iter().enumerate() {
            count = Self::live(rows, t, count);
            states = states.checked_add(count)?;
            live.push(count);
            let widest = &mut widest_by_remainder[t % longest_delay];
            *widest = (*widest).max(count.checked_mul(strip.width())?);
        }
        let widest = widest_by_remainder.iter().copied().max().unwrap_or(0);
        Some(Self {
            states,
            live,
            longest_delay,
            max_recent_live_cells: widest_by_remainder
                .into_iter()
                .fold(widest, usize::saturating_add),
        })
    }
}

impl Graph {
    /// The schedule and the highest layer of each node, which is negative if the node has no row.
    fn budget_schedule(&self, grid: Grid) -> Option<(BudgetSchedule, Vec<i32>)> {
        let sim = &self.nodes.settings.simulator_settings;
        let budget = Budget::new(sim, grid, self.nodes.relaxation);
        let phase = self.phases(budget);
        let capacity = budget.state(SimulationState::new(sim), phase[0]);
        let costs = self.edge_costs(budget, &phase)?;
        let offset = costs.offsets()?;
        let root_budget = usize::try_from(capacity + offset[0]).ok()?;
        let schedule = BudgetSchedule {
            budget,
            phase,
            offset,
            root_budget,
        };
        let hi = schedule.limits(&costs);
        Some((schedule, hi))
    }
}

impl BudgetSchedule {
    fn limits(&self, costs: &EdgeCosts) -> Vec<i32> {
        let budget = self.budget;
        let offset = &self.offset;
        let phase = &self.phase;
        let h = self.root_budget;
        let mut hi = vec![-1; costs.node_count()];
        let mut heap = std::collections::BinaryHeap::new();
        hi[0] = h as i32;
        heap.push((hi[0], NodeId(0)));
        // Largest effective budget reachable at each projected effect. Each
        // reduced cost is positive, so the first maximal pop is definitive.
        while let Some((t, NodeId(i))) = heap.pop() {
            if t != hi[i] || t < offset[i] + budget.cost(0, 2, phase[i]) {
                continue;
            }
            for e in costs.of(NodeId(i)) {
                let child = e.child as usize;
                let y = t - offset[i] - e.layers;
                let next = y + offset[child];
                if y >= 0 && next > hi[child] {
                    debug_assert!(next < t);
                    hi[child] = next;
                    heap.push((next, NodeId(child)));
                }
            }
        }
        hi
    }
}

impl Graph {
    fn reindex(&self, grid: Grid) -> Option<RowIndex<'_>> {
        let (budget_schedule, hi) = self.budget_schedule(grid)?;
        let active = BudgetSchedule::active(&hi);
        let vertices = budget_schedule.vertices(&active)?;
        // All delays are positive, so the root is the unique maximal row.
        debug_assert!(matches!(
            vertices[0].row,
            Some(ActiveRow { id: RowId(0), .. })
        ));
        // Consecutive rows with similar effects read children that are close in memory. Rows that
        // differ only in Inner Quiet are consecutive, because it is in the lowest bits of
        // `Effects`.
        let mut filled = active;
        filled.sort_unstable_by_key(|&(NodeId(i), _)| {
            let node = self.nodes.by_id()[i];
            (node.after_poor, node.effects)
        });
        let mut by_id = vec![FillRow(0); filled.len()];
        for (row, &(NodeId(i), _)) in (0..).zip(&filled) {
            by_id[usize::from(vertices[i].row?.id)] = FillRow(row);
        }
        Some(RowIndex {
            graph: self,
            budget_schedule,
            hi,
            filled,
            by_id,
            vertices,
        })
    }

    fn pack_rows(&self, grid: Grid) -> Option<(Budget, Vec<Vertex>, Rows)> {
        let index = self.reindex(grid)?;
        let filled = index.rows()?;
        let RowIndex {
            budget_schedule: BudgetSchedule { budget, .. },
            vertices,
            by_id,
            ..
        } = index;
        Some((budget, vertices, Rows { filled, by_id }))
    }
}

/// The most nodes with which the smallest table of the exact graph is likely to fit.
/// `priced` prices the specialist actions. Both graphs need nearly the same number of cells for
/// each node (within 6% in measurements).
fn exact_node_limit(
    priced: &Graph,
    progress_scale: i32,
    stop: &AtomicFlag,
) -> Result<usize, SolverException> {
    let [.., cp_step] = policy::QUANTA;
    let grid = Grid {
        cp_step,
        progress_scale,
    };
    let plan = match Plan::for_graph(priced, grid, stop) {
        Ok(plan) => plan,
        Err(error) => {
            return Ok(match error.refusal()? {
                Refusal::TableTooLarge => 0,
                _ => policy::GRAPH_LIMIT,
            });
        }
    };
    let layers = NonZeroUsize::new((policy::BLOCK_CP / cp_step) as usize);
    let Some(plan) = layers.and_then(|layers| plan.with_blocks(layers)) else {
        return Ok(0);
    };
    let nodes =
        policy::TABLE_CELLS as u64 * priced.nodes.by_id().len() as u64 / plan.cells().max(1) as u64;
    Ok(nodes.min(policy::GRAPH_LIMIT as u64) as usize)
}

// Try single layers at every CP step before blocks. Blocks at 1 CP give a
// tighter bound than single layers at 2 CP, because a block rounds the
// budget up once per lookup and the CP step rounds it on every arc. They
// also fill twice as many layers, and trying them first was slower overall
// in measurements. Return the first plan that `accept` takes. `refusals` gets
// the reason for each table that is refused.
fn choose<T>(
    graph: &Graph,
    progress_scale: i32,
    stop: &AtomicFlag,
    refusals: &mut Refusals,
    accept: &impl Fn(FittingPlan) -> Result<T, (TableError, Box<Plan>)>,
) -> Result<Option<T>, SolverException> {
    let accept = |plan: Plan| {
        plan.fitting()
            .map_err(|plan| (Refusal::TableTooLarge.into(), plan))
            .and_then(accept)
    };
    let mut plans = Vec::with_capacity(policy::QUANTA.len());
    for cp_step in policy::QUANTA {
        let grid = Grid {
            cp_step,
            progress_scale,
        };
        let error = match Plan::for_graph(graph, grid, stop) {
            Ok(plan) => match accept(plan) {
                Ok(accepted) => return Ok(Some(accepted)),
                Err((error, plan)) => {
                    plans.push(*plan);
                    error
                }
            },
            Err(error) => error,
        };
        refusals.0.push(error.refusal()?);
    }
    for mut plan in plans {
        let largest = policy::BLOCK_CP / plan.schedule.budget.grid.cp_step;
        for layers in (2..=largest as usize).filter_map(NonZeroUsize::new) {
            let Some(planned) = plan.with_blocks(layers) else {
                refusals.0.push(Refusal::TableTooLarge);
                break;
            };
            match accept(planned) {
                Ok(accepted) => return Ok(Some(accepted)),
                Err((error, refused)) => {
                    refusals.0.push(error.refusal()?);
                    plan = *refused;
                }
            }
        }
    }
    Ok(None)
}

/// Try the plans of each graph in order, until `accept` takes one.
fn select<T>(
    settings: CheckedSettings,
    stop: &AtomicFlag,
    accept: impl Fn(FittingPlan) -> Result<T, (TableError, Box<Plan>)>,
) -> Result<Selection<T>, SolverException> {
    let priced = Specialists::priced(&settings.simulator_settings)
        .map(|priced| Graph::compile(settings, stop, priced, policy::GRAPH_LIMIT));
    // In measurements, wider columns cost more labels than pricing did.
    let exact_widths = if priced.is_some() {
        1
    } else {
        policy::WIDTHS.len()
    };
    let node_limit = match &priced {
        Some(Ok(graph)) => exact_node_limit(graph, policy::WIDTHS[exact_widths - 1], stop)?,
        Some(Err(error)) => {
            error.refusal()?;
            policy::GRAPH_LIMIT
        }
        None => policy::GRAPH_LIMIT,
    };
    let exact = Graph::compile(settings, stop, Specialists::Exact, node_limit);
    let choices = [
        (Some(exact), &policy::WIDTHS[..exact_widths]),
        (priced, &policy::WIDTHS[..]),
    ];
    let mut refusals = Refusals::default();
    for (graph, widths) in choices {
        let graph = match graph {
            Some(Ok(graph)) => graph,
            Some(Err(error)) => {
                refusals.0.push(error.refusal()?);
                continue;
            }
            None => continue,
        };
        for &width in widths {
            if let Some(accepted) = choose(&graph, width, stop, &mut refusals, &accept)? {
                return Ok(Selection {
                    accepted: Some((graph.nodes, accepted)),
                    refusals,
                });
            }
        }
    }
    Ok(Selection {
        accepted: None,
        refusals,
    })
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
    // The layers before layer t that arcs can read, starting with layer t - 1. Each has a place for
    // every `FillRow`.
    past: &'a [Vec<Code>],
    strips: &'a [Strip],
    t: usize,
    finish: Code,
}

impl<'a> FillLayer<'a> {
    #[inline(always)]
    fn source(self, arc: &Arc) -> SourceRow<'a> {
        let delay = usize::from(arc.delay.get());
        let strip = self.strips[self.t - delay];
        let width = strip.width();
        let start = usize::from(arc.child) * width;
        SourceRow {
            strip,
            cells: &self.past[delay - 1][start..start + width],
        }
    }

    // Read only the completed layers. The caller has handed this task
    // exclusive access to one destination row, which starts at `CANNOT_FINISH`.
    #[inline(always)]
    fn fill_row(self, dst: &mut [Code], arcs: &[Arc]) {
        let Self {
            strips, t, finish, ..
        } = self;
        let to = strips[t];
        let mut i = 0;
        while i < arcs.len() {
            let a = &arcs[i];
            if a.start as usize > t {
                return;
            }
            relax_strip(dst, to, self.source(a), a.added, finish);
            i += 1;
        }
    }

    // Raise each cell to the smaller of the two outcomes of each touch that Poor can hit.
    #[cold]
    #[inline(never)]
    fn fill_either(self, dst: &mut [Code], touches: &[[Arc; 2]]) {
        let Self {
            strips, t, finish, ..
        } = self;
        let to = strips[t];
        let (blocks, tail) = dst.as_chunks_mut::<W>();
        debug_assert!(tail.is_empty() && blocks.len() * W == to.width());
        for touch in touches {
            if usize::from(touch[0].start) > t {
                return;
            }
            let [normal, poor] = touch
                .each_ref()
                .map(|arc| OutcomeRow::new(to, self.source(arc), arc.added, finish));
            raise_to_smaller(blocks, &normal, &poor);
        }
    }
}

impl ChunkUpdate<Row> for FillLayer<'_> {
    fn apply(&self, dst: &mut [Code], row: &Row) {
        // Above its limit, a row keeps the cells of an older layer. No arc reads them, because
        // `pack` refuses an arc whose child has too low a limit.
        if (row.limit as usize) < self.t {
            return;
        }
        dst.fill(Code::CANNOT_FINISH);
        self.fill_row(dst, &row.arcs.single);
        // This is empty in normal mode.
        if !row.arcs.either.is_empty() {
            self.fill_either(dst, &row.arcs.either);
        }
    }
}

// Fill layer t from the layers before it, starting with layer t - 1.
fn fill_layer(plan: &Plan, past: &[Vec<Code>], layer: &mut [Code], t: usize) {
    let Schedule { strips, scale, .. } = &plan.schedule;
    let update = FillLayer {
        past,
        strips,
        t,
        finish: scale.finish(),
    };
    parallel_chunks(layer, strips[t].width(), &plan.rows.filled, update);
}

fn store(plan: &Plan, values: &mut [Code], layer: &[Code], t: usize) {
    let Blocks {
        strips, origins, ..
    } = &plan.blocks;
    let b = plan.blocks.index(t);
    let strip = plan.schedule.strips[t];
    let skip = strip.lo() - strips[b].lo();
    let block = &mut values[origins[b]..origins[b + 1]];
    block
        .par_chunks_mut(strips[b].width())
        .zip(plan.rows.by_id[..plan.sizes.live[t]].par_iter())
        .with_min_len(policy::ROW_GRAIN)
        .for_each(|(dst, &row)| {
            let src = &layer[usize::from(row) * strip.width()..][..strip.width()];
            combine(&mut dst[skip..], src, 0);
        });
}

// Fill each layer in a buffer from the layers before it, and store it in its block.
fn fill_layers(plan: &Plan, stop: &AtomicFlag, values: &mut [Code]) -> Result<(), TableError> {
    let strips = &plan.schedule.strips;
    let rows = plan.rows.filled.len();
    // One buffer for each layer that an arc can read, and one for the layer being filled.
    // `rotate_right` below takes them from the end, so the last buffer is for layer 0.
    let count = plan.sizes.longest_delay.get() + 1;
    let mut recent = Vec::with_capacity(count);
    for first in (0..count).rev() {
        let widths = strips.iter().skip(first).step_by(count);
        let widest = widths.map(|strip| strip.width()).max().unwrap_or(0);
        let mut buffer = Vec::new();
        let cells = rows.checked_mul(widest);
        if cells.is_none_or(|cells| buffer.try_reserve_exact(cells).is_err()) {
            return Err(Refusal::OutOfMemory.into());
        }
        recent.push(buffer);
    }
    for (t, strip) in strips.iter().enumerate() {
        if stop.is_set() {
            return Err(TableError::Interrupted);
        }
        recent.rotate_right(1);
        let (layer, past) = recent.split_at_mut(1);
        let layer = &mut layer[0];
        layer.resize(rows * strip.width(), Code::CANNOT_FINISH);
        fill_layer(plan, past, layer, t);
        store(plan, values, layer, t);
    }
    Ok(())
}

fn fill(plan: &Plan, stop: &AtomicFlag) -> Result<Vec<Code>, TableError> {
    if stop.is_set() {
        return Err(TableError::Interrupted);
    }
    let len = plan.blocks.stored_cells();
    let mut values = Vec::new();
    if values.try_reserve_exact(len).is_err() {
        return Err(Refusal::OutOfMemory.into());
    }
    // Use all threads, because this is the first write to up to 1 GiB of memory.
    values.par_extend(rayon::iter::repeat_n(Code::CANNOT_FINISH, len));
    fill_layers(plan, stop, &mut values)?;
    Ok(values)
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
    fn build(plan: FittingPlan, stop: &AtomicFlag) -> Result<Self, (TableError, Box<Plan>)> {
        let plan = plan.into_plan();
        match fill(&plan, stop) {
            Ok(values) => Ok(Self {
                schedule: plan.schedule,
                states: plan.sizes.states,
                blocks: plan.blocks,
                values,
            }),
            Err(error) => Err((error, Box::new(plan))),
        }
    }

    #[cfg(test)]
    fn try_grid(graph: &Graph, grid: Grid, layers: usize, stop: &AtomicFlag) -> Option<Self> {
        let plan = Plan::for_graph(graph, grid, stop).ok()?;
        let plan = plan.with_blocks(layers.try_into().ok()?)?.fitting().ok()?;
        Self::build(plan, stop).ok()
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

    #[cfg(test)]
    fn check(&self, nodes: &Nodes) {
        let Self {
            schedule,
            blocks,
            values,
            ..
        } = self;
        // The recurrence can be read back only when each layer is stored.
        if !blocks.store_each_layer() {
            return;
        }
        let origins = &blocks.origins;
        let finish = schedule.scale.finish();
        let stride = values.len().div_ceil(200000).max(1);
        let Nodes {
            settings,
            relaxation,
            ..
        } = *nodes;
        let g = Graph::compile(settings, &AtomicFlag::new(), relaxation, usize::MAX).unwrap();
        assert!(g.nodes.by_id() == nodes.by_id());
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
    fn new(nodes: Nodes, table: Table, stats: &mut Statistics) -> Self {
        debug_assert_eq!(nodes.by_id().len(), table.schedule.vertices.len());
        debug_assert_eq!(nodes.relaxation, table.schedule.budget.specialists);
        stats.bound_states = stats.bound_states.saturating_add(table.states);
        stats.bound_values = stats.bound_values.saturating_add(table.values.len());
        #[cfg(test)]
        table.check(&nodes);
        Self { nodes, table }
    }

    /// Return `None` if the table has no row for `effects`.
    pub(super) fn freeze(&self, effects: Effects) -> Option<Frozen<'_>> {
        let nodes = &self.nodes;
        let place = self.locate(Node {
            effects,
            after_poor: false,
        })?;
        Some(Frozen {
            bound: self,
            place,
            account: self.table.schedule.budget.account(effects, place.phase),
            progress_needed: i32::from(nodes.settings.max_progress())
                - i32::from(nodes.muscle_memory(effects)),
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
        let planned = PlannedBound::new(query.settings(), query.stop()).ok()?;
        planned.build(query.stop(), stats).ok()?.0
    }

    #[cfg(test)]
    pub(super) fn coarse(
        query: &Query<'_>,
        progress_scale: i32,
        stats: &mut Statistics,
    ) -> Option<Self> {
        let graph = Graph::compile(
            query.settings(),
            query.stop(),
            Specialists::Exact,
            policy::GRAPH_LIMIT,
        )
        .ok()?;
        let table = Table::try_grid(
            &graph,
            Grid {
                cp_step: 2,
                progress_scale,
            },
            1,
            query.stop(),
        )?;
        Some(Self::new(graph.nodes, table, stats))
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
        let NodeId(i) = self.nodes.find(node)?;
        let Vertex { row, phase, offset } = self.table.schedule.vertices[i];
        Some(Place {
            row: row?,
            phase,
            offset,
        })
    }

    #[inline]
    pub(super) fn upper_at(&self, place: Place, s: SimulationState, earned: u32) -> Option<u32> {
        let nodes = &self.nodes;
        let budget = self.table.schedule.budget;
        let t = (budget.state(s, place.phase) + place.offset) as usize;
        let need = i32::from(nodes.settings.max_progress())
            - i32::from(s.progress)
            - i32::from(nodes.muscle_memory(s.effects));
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
}

#[cfg(test)]
mod tests;
