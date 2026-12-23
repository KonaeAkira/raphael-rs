//! An upper bound for every finishing suffix, over all lengths.
//! A discrete budget pools CP and durability. Progress is rounded to a grid.
//! If no grid fits, the proof can use the requested cap as a constant upper bound.
use super::policy;
use crate::actions::{ActionCombo, FULL_SEARCH_ACTIONS, use_action_combo};
#[cfg(test)]
use crate::tropical::Query;
use crate::tropical::algebra::{self, MaxPlus, Monomial};
use crate::{AtomicFlag, tropical::Statistics};
use raphael_sim::*;
use rayon::prelude::*;
use rustc_hash::FxHashMap;

const CP: u16 = 2000;
const DUR: u16 = 100;
const W: usize = 8;

#[derive(Clone, Copy)]
struct Grid {
    cp_step: i32,
    progress_scale: i32,
}

#[derive(Clone, Copy)]
struct Repair {
    cp: i32,
    units: i32,
}

#[derive(Clone, Copy)]
struct Budget {
    // Units are five durability points. Extra credit offsets repair overpricing.
    num: i32,
    den: i32,
    grid: Grid,
    base: i32,
    extra: i32,
    refund: i32,
}
impl Repair {
    fn options(sim: &Settings) -> [Option<Self>; 3] {
        let units = i32::from(sim.max_durability / 5) - 1;
        // Price and overpayment credit must use the same repair capacities.
        [
            sim.is_action_allowed::<MasterMend>().then_some(Self {
                cp: i32::from(const { MasterMend::CP_COST }),
                units: units.min(6),
            }),
            sim.is_action_allowed::<Manipulation>().then_some(Self {
                cp: i32::from(const { Manipulation::CP_COST }),
                units: 8,
            }),
            sim.is_action_allowed::<ImmaculateMend>().then_some(Self {
                cp: i32::from(const { ImmaculateMend::CP_COST }),
                units,
            }),
        ]
    }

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
    fn new(sim: &Settings, grid: Grid) -> Self {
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
    fn demand(self, p: i32) -> usize {
        (p.max(0) as usize * 1000).div_ceil((self.base * self.grid.progress_scale) as usize)
    }
    fn state(self, s: SimulationState, phase: i32) -> i32 {
        let d = i32::from(s.durability / 5)
            + 1
            + i32::from(s.effects.manipulation())
            + if s.effects.trained_perfection_available() || s.effects.trained_perfection_active() {
                4
            } else {
                0
            };
        let cp = i32::from(s.cp);
        let all = cp + 20 * i32::from(s.effects.heart_and_soul_available());
        (cp * self.den + d * self.num + all * self.extra / self.refund + phase)
            .div_euclid(self.grid.cp_step * self.den)
    }
}
fn key(mut e: Effects) -> Effects {
    e.set_manipulation(0);
    e.set_trained_perfection_active(false);
    e.set_trained_perfection_available(false);
    e.set_muscle_memory(0);
    if e.great_strides() > 0 {
        e.set_great_strides(3);
    }
    if e.adversarial_guard_active() {
        e.set_special_quality_state(SpecialQualityState::Normal);
    }
    e
}

/// Discovery order in the complete effect graph.
#[derive(Clone, Copy, Debug, Default, PartialOrd, Ord, PartialEq, Eq)]
#[repr(transparent)]
struct NodeId(usize);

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
struct Edge<D = NodeId> {
    child: D,
    cp: i32,
    progress: i32,
    dur: i32,
    quality: i32,
}

// A transition is first expressed in effect keys. The graph builder
// gives these keys dense indices as it encounters them.
struct Projector {
    settings: crate::SolverSettings,
    mm: i32,
}

enum Projection {
    Skip,
    Single(Edge<Effects>),
    Groundwork(Edge<Effects>, Edge<Effects>),
}

impl Projector {
    fn new(mut settings: crate::SolverSettings) -> Self {
        let sim = &mut settings.simulator_settings;
        let mm = i32::from(crate::utils::maximum_muscle_memory_utilization(sim)) + 1;
        sim.max_cp = CP + 20;
        sim.max_progress = u16::MAX;
        Self { settings, mm }
    }

    fn tick(effects: Effects) -> Option<Edge<Effects>> {
        let child = key(effects.tick_down().with_combo(Combo::None));
        if child.into_bits() == effects.into_bits() {
            return None;
        }
        Some(Edge {
            child,
            cp: 0,
            progress: 0,
            dur: 0,
            quality: 0,
        })
    }

    fn covered_by_tick(action: ActionCombo) -> bool {
        // A free tick covers these actions. The budget pays for repairs
        // and Trained Perfection separately.
        matches!(
            action,
            ActionCombo::Single(
                Action::MasterMend
                    | Action::ImmaculateMend
                    | Action::Manipulation
                    | Action::TrainedPerfection
                    | Action::Observe
            )
        )
    }

    fn short_groundwork(action: ActionCombo, effects: Effects) -> bool {
        matches!(action, ActionCombo::Single(Action::Groundwork)) && effects.waste_not() == 0
    }

    fn project(&self, effects: Effects, action: ActionCombo) -> Option<Projection> {
        if Self::covered_by_tick(action) {
            return Some(Projection::Skip);
        }
        // Trained Eye reads accumulated quality. Its opener guard can
        // survive only Heart and Soul and Quick Innovation, both worth zero.
        let state = SimulationState {
            effects,
            cp: CP,
            durability: DUR,
            progress: 0,
            quality: 0,
            unreliable_quality: 0,
        };
        let Ok(after) = use_action_combo(&self.settings, state, action) else {
            return Some(Projection::Skip);
        };
        self.reward(effects, action, after)
    }

    fn reward(
        &self,
        effects: Effects,
        action: ActionCombo,
        after: SimulationState,
    ) -> Option<Projection> {
        if after.progress == u16::MAX {
            return None;
        }
        let progress = i32::from(after.progress)
            + if after.effects.muscle_memory() != 0 {
                self.mm
            } else {
                0
            };
        let edge = Edge {
            child: key(after.effects),
            cp: i32::from(CP) - i32::from(after.cp),
            progress,
            dur: (i32::from(DUR) - i32::from(after.durability)) / 5,
            quality: i32::from(after.quality),
        };
        if Self::short_groundwork(action, effects) {
            let short = Edge {
                dur: 2,
                progress: progress / 2,
                ..edge
            };
            Some(Projection::Groundwork(edge, short))
        } else {
            Some(Projection::Single(edge))
        }
    }

    fn row(&self, effects: Effects) -> Option<Vec<Edge<Effects>>> {
        let mut row = Vec::with_capacity(FULL_SEARCH_ACTIONS.len() + 1);
        if let Some(tick) = Self::tick(effects) {
            row.push(tick);
        }
        for action in FULL_SEARCH_ACTIONS {
            match self.project(effects, action)? {
                Projection::Skip => {}
                Projection::Single(edge) => row.push(edge),
                Projection::Groundwork(full, short) => {
                    row.push(full);
                    row.push(short);
                }
            }
        }
        Some(row)
    }
}

struct EffectIndex {
    by_effects: FxHashMap<Effects, NodeId>,
    by_id: Vec<Effects>,
}

impl EffectIndex {
    fn new(start: Effects) -> Self {
        let mut by_effects = FxHashMap::default();
        by_effects.insert(start, NodeId(0));
        Self {
            by_effects,
            by_id: vec![start],
        }
    }

    fn get_or_insert(&mut self, effects: Effects) -> NodeId {
        *self.by_effects.entry(effects).or_insert_with(|| {
            let id = NodeId(self.by_id.len());
            self.by_id.push(effects);
            id
        })
    }

    fn assign_child_ids(&mut self, raw: Vec<Edge<Effects>>) -> Vec<Edge> {
        let mut row = Vec::with_capacity(raw.len());
        for edge in raw {
            let child = self.get_or_insert(edge.child);
            row.push(Edge {
                child,
                cp: edge.cp,
                progress: edge.progress,
                dur: edge.dur,
                quality: edge.quality,
            });
        }
        // Keep discovery order. The scheduled frontier groups the packed
        // arcs and removes dominated ones, including exact duplicates.
        row
    }
}

struct Graph {
    sim: Settings,
    nodes: EffectIndex,
    edges: Vec<Vec<Edge>>,
    mm: i32,
}

impl Graph {
    fn compile(settings: crate::SolverSettings, stop: &AtomicFlag, scale: i32) -> Option<Self> {
        let sim = &settings.simulator_settings;
        let start = key(Effects::initial(sim));
        let projector = Projector::new(settings);
        // Exchange progress columns for effect vertices. The separate
        // byte check below still applies to the actual table.
        let graph_limit = policy::GRAPH_LIMIT * scale as usize / policy::REGULAR as usize;
        let mut nodes = EffectIndex::new(start);
        let mut edges = Vec::new();
        while edges.len() < nodes.by_id.len() {
            if nodes.by_id.len() > graph_limit || stop.is_set() {
                return None;
            }
            let effects = nodes.by_id[edges.len()];
            let raw = projector.row(effects)?;
            let row = nodes.assign_child_ids(raw);
            edges.push(row);
        }
        Some(Self {
            nodes,
            edges,
            mm: projector.mm,
            sim: settings.simulator_settings,
        })
    }

    fn phases(&self, budget: Budget) -> Vec<i32> {
        let mut phase = Vec::with_capacity(self.nodes.by_id.len());
        for &effects in &self.nodes.by_id {
            phase.push(budget.phase(effects));
        }
        phase
    }

    fn required_offset(&self, budget: Budget, phase: &[i32], offset: &[i32], i: usize) -> i32 {
        // Compute one maximum against a fixed row input. A self-edge
        // can only increase it if no positive-delay schedule exists.
        let mut best = offset[i];
        for e in &self.edges[i] {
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

// In this relaxation more budget and less remaining demand can only
// increase the best suffix value. A larger positive gain also preserves
// the terminal option. The real search must still try the original edges.
fn frontier(v: &mut [Arc]) -> usize {
    // Each run has one destination. Keep the skyline within each run,
    // including exact ties only once.
    use std::ops::Range;

    fn covers(a: Arc, b: Arc) -> bool {
        a.delay <= b.delay && a.start <= b.start && a.gain >= b.gain && a.quality >= b.quality
    }

    fn covered(v: &[Arc], a: Arc) -> bool {
        let mut k = 0;
        while k < v.len() {
            if covers(v[k], a) {
                return true;
            }
            k += 1;
        }
        false
    }

    fn insert(v: &mut [Arc], run: Range<usize>, a: Arc) -> usize {
        let mut j = run.start;
        let mut used = run.end;
        while j < used {
            if covers(a, v[j]) {
                used -= 1;
                v[j] = v[used];
            } else {
                j += 1;
            }
        }
        v[used] = a;
        used + 1
    }

    fn step(v: &mut [Arc], run: Range<usize>, a: Arc) -> Range<usize> {
        let start = if run.start < run.end && v[run.start].child != a.child {
            run.end
        } else {
            run.start
        };
        if covered(&v[start..run.end], a) {
            start..run.end
        } else {
            start..insert(v, start..run.end, a)
        }
    }

    let mut run = 0..0;
    let mut i = 0;
    while i < v.len() {
        let a = v[i];
        run = step(v, run, a);
        i += 1;
    }
    run.end
}

struct Row {
    #[cfg(test)]
    original: NodeId,
    limit: usize,
    arcs: Vec<Arc>,
}
// Nonnegative potentials give a progress bound on EVERY walk, including
// a prefix stopped before a finish. If certification fails, keep all lanes.
#[derive(Clone, Copy)]
struct Strip {
    lo: usize,
    width: usize,
}
impl Row {
    fn required_credit(&self, credit: &[i64], slope: i64, current: i64) -> i64 {
        let tick_price = [-slope];
        let mut best = MaxPlus(current);
        for e in &self.arcs {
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

    fn certify(rows: &[Row], step: i32, stop: &AtomicFlag) -> Option<Self> {
        let rate = policy::PROGRESS_RATE * i64::from(step);
        assert!(rate >= 0);
        let mut credit = vec![0i64; rows.len()];
        for _ in 0..policy::MAX_RELAXATIONS {
            if stop.is_set() {
                return None;
            }
            if !Self::sweep(rows, &mut credit, rate) {
                // Every arc satisfies 8*gain <= rate*delay + credit[i] - credit[j].
                return Some(Self {
                    rate,
                    root: credit[0],
                    max: Self::largest(&credit),
                });
            }
        }
        None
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
        let lo = (target - past) / W * W;
        Strip::padded(lo, future)
    }
}

impl Strip {
    fn padded(lo: usize, high: usize) -> Self {
        let width = (lo.max(high) + 1 - lo).next_multiple_of(W);
        Self { lo, width }
    }
}

fn strips(rows: &[Row], h: usize, target: usize, step: i32, stop: &AtomicFlag) -> Vec<Strip> {
    let len = h + 1;
    let Some(bound) = ProgressBound::certify(rows, step, stop) else {
        return vec![Strip::padded(0, target); len];
    };
    let mut bands = Vec::with_capacity(len);
    for t in 0..len {
        bands.push(bound.band(h, t, target));
    }
    bands
}

use wide::u16x8 as Lanes;

// Encoded upper bounds combine by max and saturating addition.
// Zero pads the table. Adding quality can raise a zero lane, so terminal
// credit and out-of-strip values need explicit handling.
#[derive(Clone, Copy)]
#[repr(transparent)]
struct Capped<T>(T);

macro_rules! capped {
    ($ty:ty) => {
        impl std::ops::Add for Capped<$ty> {
            type Output = Self;
            fn add(self, other: Self) -> Self {
                Self(self.0.max(other.0))
            }
        }
        impl std::ops::Mul for Capped<$ty> {
            type Output = Self;
            fn mul(self, other: Self) -> Self {
                Self(self.0.saturating_add(other.0))
            }
        }
    };
}
capped!(u16);
capped!(Lanes);

// A strip reads one shifted interval. Values before it receive the
// terminal or padding credit. Values beyond it stay untouched.
struct Window {
    head: usize,
    start: usize,
    size: usize,
}

#[inline(always)]
fn window(dst: Strip, src: Strip, gain: u16) -> Window {
    use std::cmp::{max, min};
    let Strip { lo: low, width } = dst;
    let Strip {
        lo: from,
        width: available,
    } = src;
    let shift = from + gain as usize;
    let finish = if from == 0 && gain != 0 { 1 } else { 0 };
    let cut = shift + finish;
    let head = min(cut.saturating_sub(low), width);
    let start = min(max(low, cut) - shift, available);
    let size = min(width - head, available - start);
    Window { head, start, size }
}

#[inline(always)]
fn prefix_value(src: &[u16], from: usize, head: usize, quality: u16, bias: u16) -> u16 {
    if head == 0 {
        0
    } else if from == 0 {
        ((Capped(src[0]) + Capped(bias)) * Capped(quality)).0
    } else {
        u16::MAX
    }
}

#[inline(always)]
fn combine(blocks: &mut [[u16; 8]], parts: &[[u16; 8]], skip: usize, quality: u16) {
    let start = std::cmp::min(skip, parts.len());
    let parts = &parts[start..parts.len()];
    let count = std::cmp::min(blocks.len(), parts.len());
    let q = Capped(Lanes::splat(quality));
    let mut k = 0;
    while k < count {
        let value = algebra::relax(
            Capped(Lanes::new(blocks[k])),
            Capped(Lanes::new(parts[k])),
            q,
        );
        blocks[k] = value.0.to_array();
        k += 1;
    }
}

#[inline(always)]
fn relax_strip(dst: &mut [u16], low: usize, src: &[u16], from: usize, arc: &Arc, bias: u16) {
    use std::cmp::max;
    let gain = arc.gain;
    let quality = arc.quality;
    if gain == 0 {
        // Both strips are eight-aligned and earlier origins never exceed low.
        let skip = (low - from) / 8;
        combine(
            dst.as_chunks_mut::<8>().0,
            src.as_chunks::<8>().0,
            skip,
            quality,
        );
        return;
    }
    let Window { head, start, size } = window(
        Strip {
            lo: low,
            width: dst.len(),
        },
        Strip {
            lo: from,
            width: src.len(),
        },
        gain,
    );
    let best = prefix_value(src, from, head, quality, bias);
    let mut j = 0;
    while j < head {
        dst[j] = max(dst[j], best);
        j += 1;
    }
    let input = &src[start..start + size];
    let output = &mut dst[head..head + size];
    let (blocks, tail) = output.as_chunks_mut::<8>();
    let (parts, rest) = input.as_chunks::<8>();
    combine(blocks, parts, 0, quality);
    let mut i = 0;
    while i < tail.len() {
        tail[i] = algebra::relax(Capped(tail[i]), Capped(rest[i]), Capped(quality)).0;
        i += 1;
    }
}

// Read only the completed layers. The caller has handed this task
// exclusive access to one initially zero destination row.
#[inline]
fn fill_row(
    dst: &mut [u16],
    past: &[u16],
    origins: &[usize],
    strips: &[Strip],
    arcs: &[Arc],
    t: usize,
    bias: u16,
) {
    let mut i = 0;
    while i < arcs.len() {
        let a = &arcs[i];
        if a.start as usize > t {
            return;
        }
        let prev = t - a.delay as usize;
        let row = strips[prev];
        let off = origins[prev] + usize::from(a.child) * row.width;
        let src = &past[off..off + row.width];
        relax_strip(dst, strips[t].lo, src, row.lo, a, bias);
        i += 1;
    }
}

// Only active effects have a row. Keep its address and the corresponding
// budget transformation in a single lookup.
#[derive(Clone, Copy)]
struct Vertex {
    phase: i32,
    offset: i32,
    row: Option<RowId>,
}

struct Schedule {
    target: u16,
    budget: Budget,
    vertices: Vec<Vertex>,
    rows: Vec<Row>,
    origins: Vec<usize>,
    strips: Vec<Strip>,
    states: usize,
}

pub(super) struct Bound {
    graph: Graph,
    schedule: Schedule,
    values: Vec<u16>,
}

struct Lookup {
    row: RowId,
    demand: usize,
    earned: u16,
}

#[inline]
fn read_cell(values: &[u16], origin: usize, strip: Strip, cell: Lookup, target: u16) -> i32 {
    let Strip { lo, width } = strip;
    let Lookup {
        row,
        demand,
        earned,
    } = cell;
    if demand < lo {
        return i32::from(target);
    }
    if demand - lo >= width {
        return -1;
    }
    let code = values[origin + usize::from(row) * width + (demand - lo)];
    i32::from(earned) + i32::from(code) - i32::from(u16::MAX - target)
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
    active: Vec<NodeId>,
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
            child: self.vertices[child].row?,
            gain: u16::try_from(budget_schedule.budget.demand(e.progress)).ok()?,
            quality: u16::try_from(e.quality).ok()?,
        }))
    }

    fn row(&self, node: NodeId, edges: &[Edge]) -> Option<Row> {
        let mut arcs = Vec::new();
        for e in edges {
            if let Packed::Active(arc) = self.pack(node, e)? {
                arcs.push(arc);
            }
        }
        // Group the smaller, packed arcs after removing inactive edges.
        arcs.sort_unstable_by_key(|e| e.child);
        let kept = frontier(&mut arcs);
        arcs.truncate(kept);
        arcs.sort_unstable_by_key(|e| e.start);
        Some(Row {
            #[cfg(test)]
            original: node,
            limit: self.hi[node.0] as usize,
            arcs,
        })
    }

    fn rows(&self, edges: &[Vec<Edge>]) -> Option<Vec<Row>> {
        let mut rows = Vec::with_capacity(self.active.len());
        for &node in &self.active {
            rows.push(self.row(node, &edges[node.0])?);
        }
        Some(rows)
    }
}

impl BudgetSchedule {
    fn active(hi: &[i32]) -> Vec<NodeId> {
        let mut active = Vec::new();
        for (i, &ceiling) in hi.iter().enumerate() {
            if ceiling >= 0 {
                active.push(NodeId(i));
            }
        }
        // Break ties by discovery ID so equal budgets have a unique layout.
        active.sort_unstable_by_key(|&node| (-hi[node.0], node));
        active
    }

    fn vertices(&self, active: &[NodeId]) -> Option<Vec<Vertex>> {
        let mut vertices = Vec::with_capacity(self.phase.len());
        for i in 0..self.phase.len() {
            vertices.push(Vertex {
                phase: self.phase[i],
                offset: self.offset[i],
                row: None,
            });
        }
        for (j, &node) in active.iter().enumerate() {
            vertices[node.0].row = Some(RowId(u32::try_from(j).ok()?));
        }
        Some(vertices)
    }
}

struct Layout {
    states: usize,
    origins: Vec<usize>,
}

impl Layout {
    // At larger budgets the prefix of live rows can only shrink. Each
    // discarded row is inspected once across the whole table.
    fn live(rows: &[Row], t: usize, mut count: usize) -> usize {
        while count != 0 && rows[count - 1].limit < t {
            count -= 1;
        }
        count
    }

    fn plan(rows: &[Row], strips: &[Strip]) -> Option<Self> {
        let mut states = 0usize;
        let mut origins = vec![0usize];
        let mut count = rows.len();
        for (t, strip) in strips.iter().enumerate() {
            count = Self::live(rows, t, count);
            states = states.checked_add(count)?;
            let total = count.checked_mul(strip.width)?;
            origins.push(origins[t].checked_add(total)?);
        }
        Some(Self { states, origins })
    }
}

impl Graph {
    fn budget_schedule(&self, grid: Grid) -> Option<BudgetSchedule> {
        let sim = &self.sim;
        let budget = Budget::new(sim, grid);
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
            for e in &self.edges[i] {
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
        debug_assert!(matches!(vertices[0].row, Some(RowId(0))));
        Some(RowIndex {
            budget_schedule,
            hi,
            active,
            vertices,
        })
    }

    // All grids reuse the same effects and simulator transitions. Each grid
    // must establish positive delays and fresh storage bounds before filling.
    fn schedule(&self, grid: Grid, stop: &AtomicFlag) -> Option<Schedule> {
        let sim = &self.sim;
        let index = self.reindex(grid)?;
        let rows = index.rows(&self.edges)?;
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
            budget.demand(i32::from(sim.max_progress)),
            grid.cp_step,
            stop,
        );
        if stop.is_set() {
            return None;
        }
        let Layout { states, origins } = Layout::plan(&rows, &strips)?;
        let len = origins[h + 1];
        if len > policy::TABLE_CELLS {
            return None;
        }
        Some(Schedule {
            target: sim.max_quality,
            budget,
            vertices,
            rows,
            strips,
            origins,
            states,
        })
    }

    fn try_grid(&self, grid: Grid, stop: &AtomicFlag) -> Option<(Schedule, Vec<u16>)> {
        if stop.is_set() {
            return None;
        }
        let schedule = self.schedule(grid, stop)?;
        let values = schedule.fill(stop)?;
        Some((schedule, values))
    }

    fn choose(&self, rapid: bool, stop: &AtomicFlag) -> Option<(Schedule, Vec<u16>)> {
        let vertices = self.edges.len();
        if vertices <= policy::GRAPH_LIMIT {
            for cp_step in policy::QUANTA {
                let grid = Grid {
                    cp_step,
                    progress_scale: policy::REGULAR,
                };
                if let Some(data) = self.try_grid(grid, stop) {
                    return Some(data);
                }
            }
        }
        if rapid {
            let grid = Grid {
                cp_step: 2,
                progress_scale: policy::fallback_scale(vertices),
            };
            return self.try_grid(grid, stop);
        }
        None
    }

    fn finish(self, data: (Schedule, Vec<u16>), stats: &mut Statistics) -> Bound {
        let (schedule, values) = data;
        stats.bound_states = stats.bound_states.saturating_add(schedule.states);
        stats.bound_values = stats.bound_values.saturating_add(values.len());
        let bound = Bound {
            graph: self,
            schedule,
            values,
        };
        #[cfg(test)]
        bound.check();
        bound
    }
}

trait ChunkUpdate<T>: Sync {
    fn apply(&self, dst: &mut [u16], row: &T);
}

fn parallel_chunks<T: Sync>(
    dst: &mut [u16],
    width: usize,
    rows: &[T],
    update: impl ChunkUpdate<T>,
) {
    dst.par_chunks_mut(width)
        .zip(rows.par_iter())
        .with_min_len(policy::ROW_GRAIN)
        .for_each(|(part, row)| update.apply(part, row));
}

struct Layer<'a> {
    past: &'a [u16],
    table: &'a Schedule,
    t: usize,
    bias: u16,
}

impl ChunkUpdate<Row> for Layer<'_> {
    fn apply(&self, dst: &mut [u16], row: &Row) {
        fill_row(
            dst,
            self.past,
            &self.table.origins,
            &self.table.strips,
            &row.arcs,
            self.t,
            self.bias,
        );
    }
}

impl Schedule {
    fn fill_layer(&self, values: &mut [u16], t: usize, bias: u16) {
        let Self {
            rows,
            origins,
            strips,
            ..
        } = self;
        let (past, rest) = values.split_at_mut(origins[t]);
        let width = strips[t].width;
        let layer = &mut rest[..origins[t + 1] - origins[t]];
        parallel_chunks(
            layer,
            width,
            rows,
            Layer {
                past,
                table: self,
                t,
                bias,
            },
        );
    }

    fn fill_all(&self, stop: &AtomicFlag, values: &mut [u16], bias: u16) -> Option<()> {
        for t in 0..self.strips.len() {
            if stop.is_set() {
                return None;
            }
            self.fill_layer(values, t, bias);
        }
        Some(())
    }

    fn fill(&self, stop: &AtomicFlag) -> Option<Vec<u16>> {
        let origins = &self.origins;
        let len = *origins.last()?;
        let mut values = Vec::new();
        values.try_reserve_exact(len).ok()?;
        values.resize(len, 0u16);
        let bias = u16::MAX - self.target;
        // A legal zero-gain finish has code bias. Unreachable entries start
        // lower. Their artificial values can only loosen the upper bound.
        self.fill_all(stop, &mut values, bias)?;
        Some(values)
    }
}

impl Bound {
    #[cfg(test)]
    pub(super) fn build(query: &Query<'_>, stats: &mut Statistics) -> Option<Self> {
        Self::construct(query.settings(), query.stop(), stats)
    }

    pub(super) fn construct(
        settings: crate::SolverSettings,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Option<Self> {
        let sim = settings.simulator_settings;
        let rapid =
            sim.stellar_steady_hand_charges > 0 && sim.is_action_allowed::<RapidSynthesis>();
        let max_scale = if rapid {
            policy::RAPID
        } else {
            policy::REGULAR
        };
        let graph = Graph::compile(settings, stop, max_scale)?;
        let data = graph.choose(rapid, stop)?;
        Some(graph.finish(data, stats))
    }

    #[cfg(test)]
    pub(super) fn coarse(
        query: &Query<'_>,
        progress_scale: i32,
        stats: &mut Statistics,
    ) -> Option<Self> {
        let graph = Graph::compile(query.settings(), query.stop(), progress_scale)?;
        let data = graph.try_grid(
            Grid {
                cp_step: 2,
                progress_scale,
            },
            query.stop(),
        )?;
        Some(graph.finish(data, stats))
    }

    pub(super) fn upper(&self, s: SimulationState) -> i32 {
        let g = &self.graph;
        let target = self.schedule.target;
        let schedule = &self.schedule;
        let Some(&NodeId(i)) = g.nodes.by_effects.get(&key(s.effects)) else {
            return i32::from(target);
        };
        let v = schedule.vertices[i];
        let Some(row) = v.row else {
            return i32::from(target);
        };
        let t = (schedule.budget.state(s, v.phase) + v.offset) as usize;
        if schedule.rows[usize::from(row)].limit < t {
            return i32::from(target);
        }
        let need = i32::from(g.sim.max_progress)
            - i32::from(s.progress)
            - if s.effects.muscle_memory() > 0 {
                g.mm
            } else {
                0
            };
        let cell = Lookup {
            row,
            demand: schedule.budget.demand(need),
            earned: s.quality,
        };
        read_cell(
            &self.values,
            schedule.origins[t],
            schedule.strips[t],
            cell,
            target,
        )
    }

    #[cfg(test)]
    fn check(&self) {
        let schedule = &self.schedule;
        let bias = u16::MAX - self.graph.sim.max_quality;
        let stride = self.values.len().div_ceil(200000).max(1);
        let g = &self.graph;
        for slot in (0..self.values.len()).step_by(stride) {
            let t = schedule.origins.partition_point(|&v| v <= slot) - 1;
            let k = slot - schedule.origins[t];
            let row = schedule.strips[t];
            let j = k / row.width;
            let p = k % row.width + row.lo;
            let NodeId(i) = schedule.rows[j].original;
            let v = schedule.vertices[i];
            let y = t as i32 - v.offset;
            let mut best = 0;
            if y >= schedule.budget.cost(0, 2, v.phase) {
                for e in &g.edges[i] {
                    let NodeId(child) = e.child;
                    let cost =
                        schedule
                            .budget
                            .cost(e.cp, e.dur, v.phase - schedule.vertices[child].phase);
                    if y < cost {
                        continue;
                    }
                    let next = (y - cost + schedule.vertices[child].offset) as usize;
                    let r = schedule.budget.demand(e.progress);
                    let row = schedule.strips[next];
                    let idx = p.saturating_sub(r);
                    if idx < row.lo {
                        best = u16::MAX;
                        continue;
                    }
                    if idx - row.lo >= row.width {
                        continue;
                    }
                    let pos = schedule.origins[next]
                        + usize::from(schedule.vertices[child].row.unwrap()) * row.width
                        + idx
                        - row.lo;
                    assert!(next < t && pos < schedule.origins[next + 1]);
                    let v = self.values[pos].max(if p <= r && e.progress > 0 { bias } else { 0 });
                    best = best.max(v.saturating_add(e.quality as u16));
                }
            }
            assert_eq!(self.values[slot], best, "{t} {i} {y} {p}");
        }
    }
}

#[cfg(test)]
mod tests;
