//! The relaxation keeps exact macro length and the last progress action.
//! CP, spent durability and the opportunity cost of a repair get separate prices.
//! So does each use of Heart and Soul, which the relaxation allows repeatedly.
//!
//! Any legal suffix maps to a walk covering both credited deficits.
//! Taking the minimum across all tested prices tightens the bound.
//! Only an evaluated price can rule out a suffix. The model and tolerance
//! below determine whether another table is worth constructing.
use super::{CheckedSettings, DEFAULT_HORIZON, MAX_HORIZON, Query, Statistics};
use crate::AtomicFlag;
use crate::tropical::{
    algebra::{self, Binomial, MaxPlus, Monomial},
    graph::{self, BoundError, GraphError, Moves, Node, NodeId, Relaxation, Step, WorstCase},
    shared_action::{Located, SharedAction},
    state_block::{StateBlock, durability_units},
};
use raphael_sim::*;
use rayon::prelude::*;
use std::{num::NonZeroU8, ops::RangeInclusive, slice::from_ref};

const NEG: i32 = -1_000_000_000;
const UNIT: i32 = 64;
const W: usize = 4;
const MAXIMUM_PRICES: usize = 12;
const MAXIMUM_TABLE_BYTES: usize = 1300 << 20;
const TOLERANCE: i64 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Axis {
    Progress,
    Quality,
}

impl Axis {
    // Policy only. A horizon of fully traited Basic Synthesis under
    // Veneration supplies 1.8 base units per step before rounding.
    // For larger demands, take the smaller normalized axis as columns.
    pub(super) fn select(sim: &Settings) -> Self {
        if 5 * u32::from(sim.max_progress)
            > 9 * u32::from(DEFAULT_HORIZON) * u32::from(sim.base_progress)
            && u32::from(sim.max_quality) * u32::from(sim.base_progress)
                < u32::from(sim.max_progress) * u32::from(sim.base_quality)
        {
            Self::Quality
        } else {
            Self::Progress
        }
    }
}

#[derive(Clone, Copy)]
struct Grid {
    axis: Axis,
    base: usize,
    /// The number of columns that cover the demand.
    rows: usize,
    specialist: bool,
    /// Whether states record that Heart and Soul was used. If not, a price
    /// charges each use.
    exact_heart: bool,
    stellar: bool,
}

impl Grid {
    fn new(sim: &Settings, axis: Axis, exact_heart: bool) -> Self {
        let base = match axis {
            Axis::Progress => sim.base_progress,
            Axis::Quality => sim.base_quality,
        };
        let mut grid = Self {
            axis,
            base: 3 * usize::from(base),
            exact_heart,
            rows: 0,
            stellar: sim.stellar_steady_hand_charges != 0,
            specialist: sim.is_action_allowed::<HeartAndSoul>()
                || sim.is_action_allowed::<QuickInnovation>(),
        };
        let (demand, _) = grid.project(sim.max_progress.into(), sim.max_quality.into());
        grid.rows = (demand as usize + 1).next_multiple_of(W);
        grid
    }

    // Any completion must cover both deficits. On either axis the sum
    // of rounded gains covers the rounded sum. The other coordinate is
    // an integer reward, with prices applied only after this projection.
    #[inline(always)]
    fn project(self, progress: i32, quality: i32) -> (i32, i32) {
        let (amount, reward) = match self.axis {
            Axis::Progress => (progress, quality),
            Axis::Quality => (quality, progress),
        };
        // Integer division is not vectorized. The numerator is below 2^24, so this is exact.
        let base = self.base as i32;
        let demand = (amount * 20 + base - 1) as f32 / base as f32;
        (demand as i32, reward)
    }
}

impl Relaxation for Grid {
    type Edge = Edge;
    const NODE_LIMIT: usize = 24_000;

    fn key(self, mut e: Effects) -> Effects {
        if self.specialist {
            if !self.exact_heart {
                e.set_heart_and_soul_available(true);
            }
            e.set_quick_innovation_available(true);
        }
        // The remaining count gates only activation. Renewing a charge
        // keeps every legal transition. The timer and Expedience are exact.
        if self.stellar {
            e.set_stellar_steady_hand_charges(1);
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
        let (gain, reward) = self.project(step.progress, quality.into());
        Edge {
            child,
            steps: usize::from(step.action.steps()),
            gain: gain as usize,
            synthesis: step.synthesis,
            cp: step.cp,
            dur: step.dur,
            heart: i32::from(step.action.actions().contains(&Action::HeartAndSoul)),
            reward,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Edge {
    child: NodeId,
    steps: usize,
    gain: usize,
    synthesis: bool,
    cp: i32,
    dur: i32,
    /// Uses of Heart and Soul.
    heart: i32,
    reward: i32,
}

// Powers are signed balances of CP, five-point durability units, ticks and
// uses of Heart and Soul.
type Term = Monomial<4>;
const D: Term = Term::variable(1);
const T: Term = Term::variable(2);

impl Edge {
    fn term(&self) -> Term {
        Term::new(self.reward, [-self.cp, -self.dur, 0, -self.heart])
    }
}

fn optional_perfection() -> Binomial<4> {
    Term::ONE + D.powi(4) / T
}

fn perfection_index(effects: Effects) -> usize {
    usize::from(effects.trained_perfection_available())
        | usize::from(effects.trained_perfection_active()) << 1
}

fn budget(state: SimulationState, k: usize) -> Term {
    // The final action can overdraw one unit. Manipulation cannot
    // restore durability on that last action.
    // `(durability + 9) / 5` equals `durability.div_ceil(5) + 1`.
    let ticks = usize::from(state.effects.manipulation()).min(k.saturating_sub(1));
    let cap = i32::from((state.durability + 9) / 5) + ticks as i32;
    let heart = i32::from(state.effects.heart_and_soul_available());
    Term::new(0, [i32::from(state.cp), cap, 0, heart])
}

type Graph = graph::Graph<Grid>;

impl Graph {
    fn compile(
        settings: CheckedSettings,
        axis: Axis,
        exact_heart: bool,
        stop: &AtomicFlag,
    ) -> Result<Self, GraphError> {
        let grid = Grid::new(&settings.simulator_settings, axis, exact_heart);
        let mut graph = Self::build(grid, settings, stop)?;
        let key = |e: &Edge| {
            (
                e.child,
                e.steps,
                e.gain,
                e.cp,
                e.dur,
                e.heart,
                e.reward,
                e.synthesis,
            )
        };
        for row in &mut graph.edges {
            row.single.sort_unstable_by_key(key);
            row.single.dedup();
            row.either
                .sort_unstable_by_key(|pair| pair.each_ref().map(key));
            row.either.dedup();
        }
        Ok(graph)
    }
    fn size(&self) -> usize {
        self.relaxation.rows * self.edges.len()
    }
}

// Prices in units of 1/UNIT reward points. All pruning uses integers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
struct Prices {
    cp: i32,
    dur: i32,
    tick: i32,
    heart: i32,
}
impl Prices {
    fn coordinates(self) -> [i32; 4] {
        [self.cp, self.dur, self.tick, self.heart]
    }

    fn value(self, term: Term) -> MaxPlus<i32> {
        term.eval(self.coordinates(), UNIT)
    }

    fn perfection(self, effects: Effects) -> MaxPlus<i32> {
        if effects.trained_perfection_active() {
            self.value(D.powi(4))
        } else if effects.trained_perfection_available() {
            // Spending the unused ability consumes one credited tick.
            optional_perfection().eval(self.coordinates(), UNIT)
        } else {
            MaxPlus(0)
        }
    }
}
// Each witness gives an affine lower bound on the convex relaxed reward.
// Optimize the accumulated cuts exactly in four dimensions. The fifth
// coordinate, the objective value, is recovered by choosing an active cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, PartialOrd, Ord)]
struct PriceCut {
    q: i64,
    g: [i64; 4],
}
impl From<Term> for PriceCut {
    fn from(term: Term) -> Self {
        Self {
            q: i64::from(term.coefficient),
            g: term.powers.map(i64::from),
        }
    }
}
impl PriceCut {
    fn minus(self, b: Self) -> Self {
        Self {
            q: self.q - b.q,
            g: std::array::from_fn(|i| self.g[i] - b.g[i]),
        }
    }
    fn eval(self, x: [i64; 4], den: i64) -> i64 {
        self.q * den + dot(self.g, x)
    }
}
fn dot(a: [i64; 4], b: [i64; 4]) -> i64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]
}
// The vector orthogonal to three others: dot(cross(a, b, c), d) = det(a, b, c, d).
fn cross(a: [i64; 4], b: [i64; 4], c: [i64; 4]) -> [i64; 4] {
    let minor = |i: usize, j: usize, k: usize| {
        a[i] * (b[j] * c[k] - b[k] * c[j]) - a[j] * (b[i] * c[k] - b[k] * c[i])
            + a[k] * (b[i] * c[j] - b[j] * c[i])
    };
    [
        -minor(1, 2, 3),
        minor(0, 2, 3),
        -minor(0, 1, 3),
        minor(0, 1, 2),
    ]
}

struct PriceDomain {
    // Require each inequality g·p <= 0.
    inequalities: Vec<PriceCut>,
}
impl PriceDomain {
    fn new(sim: &Settings, exact_heart: bool) -> Self {
        let mut p = vec![[-1, 0, 0, 0], [0, -1, 0, 0], [0, 0, -1, 0], [0, 0, 0, -1]];
        // A repair that restores at most m units for c CP requires
        // tick >= m * dur - c * cp. All prices are nonnegative.
        let units = i64::from(sim.max_durability.div_ceil(5))
            .saturating_sub(1)
            .max(0);
        if sim.is_action_allowed::<MasterMend>() {
            p.push([-i64::from(MasterMend::CP_COST), units.min(6), -1, 0]);
        }
        if sim.is_action_allowed::<Manipulation>() {
            p.push([-i64::from(Manipulation::CP_COST), 8, -1, 0]);
        }
        if sim.is_action_allowed::<ImmaculateMend>() {
            p.push([-i64::from(ImmaculateMend::CP_COST), units, -1, 0]);
        }
        if exact_heart {
            p.push([0, 0, 0, 1]);
        }
        Self {
            inequalities: p.into_iter().map(|g| PriceCut { q: 0, g }).collect(),
        }
    }

    fn prices(&self, x: [i64; 4], den: i64) -> Option<Prices> {
        let round = |v: i64| i32::try_from((v * i64::from(UNIT) + den / 2) / den).ok();
        let cp = round(x[0])?;
        let dur = round(x[1])?;
        let mut tick = round(x[2])?;
        let heart = round(x[3])?;
        if cp > 100_000 || dur > 1_000_000 || heart > 9_000_000 {
            return None;
        }
        for h in self.inequalities.iter().skip(4) {
            tick = tick.max(i32::try_from(dot(h.g, [i64::from(cp), i64::from(dur), 0, 0])).ok()?);
        }
        if tick > 9_000_000 {
            return None;
        }
        Some(Prices {
            cp,
            dur,
            tick,
            heart,
        })
    }

    // Minimize max(0, max(cuts)). Inside the cell of one active cut this
    // objective is affine. Four independent planes define a vertex.
    fn lower(&self, cuts: &[PriceCut]) -> (i64, i64, Option<Prices>) {
        let mut best = (i64::MAX, 1, None);
        let mut faces = self.inequalities.clone();
        for &c in cuts {
            faces.truncate(self.inequalities.len());
            faces.extend(cuts.iter().filter(|&&b| c != b).map(|&b| b.minus(c)));
            for i in 3..faces.len() {
                let u = faces[i];
                for j in 2..i {
                    let v = faces[j];
                    for k in 1..j {
                        let w = faces[k];
                        let uvw = cross(u.g, v.g, w.g);
                        if uvw == [0; 4] {
                            continue;
                        }
                        for &z in &faces[..k] {
                            // Solve g·x = -q on the four planes by Cramer's rule.
                            let d = dot(uvw, z.g);
                            if d == 0 {
                                continue;
                            }
                            let vwz = cross(v.g, w.g, z.g);
                            let uwz = cross(u.g, w.g, z.g);
                            let uvz = cross(u.g, v.g, z.g);
                            let x = std::array::from_fn(|t| {
                                (vwz[t] * u.q - uwz[t] * v.q + uvz[t] * w.q - uvw[t] * z.q)
                                    * d.signum()
                            });
                            let den = d.abs();
                            if x.iter().any(|&p| p < 0) {
                                continue;
                            }
                            debug_assert!([u, v, w, z].iter().all(|f| f.eval(x, den) == 0));
                            let y = c.eval(x, den);
                            if y < 0
                                || i128::from(y) * i128::from(best.1)
                                    >= i128::from(best.0) * i128::from(den)
                            {
                                continue;
                            }
                            if faces.iter().any(|l| l.eval(x, den) > 0) {
                                continue;
                            }
                            best = (y, den, self.prices(x, den));
                            if y == 0 {
                                return best;
                            }
                        }
                    }
                }
            }
        }
        best
    }
}
#[derive(Clone, Copy)]
struct PricePlan {
    layers: usize,
}

impl PricePlan {
    fn new(layers: usize) -> Option<Self> {
        // Every price includes the zero-length layer.
        (layers > usize::from(DEFAULT_HORIZON)).then_some(Self { layers })
    }

    fn for_graph(g: &Graph) -> Option<Self> {
        let bytes = g
            .relaxation
            .rows
            .checked_mul(g.edges.len())?
            .checked_mul(size_of::<MaxPlus<i32>>())?;
        Self::new(MAXIMUM_TABLE_BYTES / bytes)
    }

    // The number of prices whose tables all fit when they reach length `end`.
    fn price_limit(self, end: usize) -> usize {
        MAXIMUM_PRICES.min(self.layers / (end.max(usize::from(DEFAULT_HORIZON)) + 1))
    }

    fn layers_per_price(self, end: usize) -> usize {
        self.layers / self.price_limit(end)
    }

    // Keep every original price through the default horizon. Beyond it,
    // trade at most one price for additional length layers.
    fn extended_horizon(self, prices: usize) -> u8 {
        let keep = prices.saturating_sub(1).max(1);
        (self.layers / keep - 1).min(usize::from(MAX_HORIZON)) as u8
    }
}

// The tables share the layers in `plan`. Tables are added, extended and
// dropped only here, so that their reservations always fit in the plan.
struct PriceTables {
    g: Graph,
    plan: PricePlan,
    tables: Vec<PriceTable>,
}

impl PriceTables {
    fn full(&self, end: usize) -> bool {
        self.tables.len() >= self.plan.price_limit(end)
    }

    fn add(
        &mut self,
        horizon: usize,
        end: usize,
        price: Prices,
        stats: &mut Statistics,
    ) -> Option<()> {
        let most = self.plan.layers_per_price(end);
        self.tables
            .push(PriceTable::new(&self.g, horizon, most, price, stats)?);
        Some(())
    }

    // Extend the newest price first, for as long as `more` returns true.
    // Drop a price only when tables of this length do not all fit, starting
    // with the oldest. The first price is always zero, so its table ignores CP
    // and durability and excludes the fewest states.
    fn extend_to(
        &mut self,
        end: usize,
        stop: &AtomicFlag,
        stats: &mut Statistics,
        mut more: impl FnMut(&PriceTable) -> bool,
    ) -> Result<(), BoundError> {
        let excess = self.tables.len().saturating_sub(self.plan.price_limit(end));
        self.tables.drain(..excess);
        let most = self.plan.layers_per_price(end);
        for table in self.tables.iter_mut().rev() {
            table.extend(&self.g, end, most, stop, stats)?;
            if !more(table) {
                break;
            }
        }
        Ok(())
    }
}

#[inline(always)]
fn relax_row(dst: &mut [MaxPlus<i32>], src: &[MaxPlus<i32>], gain: usize, weight: MaxPlus<i32>) {
    let n = gain.min(dst.len());
    let head = src[0] * weight;
    for v in &mut dst[..n] {
        *v += head;
    }
    let (blocks, tail) = dst[n..].as_chunks_mut::<W>();
    let (input, _) = src.as_chunks::<W>();
    let gain = weight.splat();
    for (v, u) in blocks.iter_mut().zip(input) {
        let best = algebra::relax(MaxPlus::pack(*v), MaxPlus::pack(*u), gain);
        *v = best.unpack();
    }
    for (v, u) in tail.iter_mut().zip(&src[blocks.len() * W..]) {
        *v = algebra::relax(*v, *u, weight);
    }
}

// Raise each cell to the smaller of the two outcomes of each touch that Poor can hit.
#[cold]
#[inline(never)]
fn relax_either(
    dst: &mut [MaxPlus<i32>],
    past: &[MaxPlus<i32>],
    stride: usize,
    k: usize,
    touches: &[[Edge; 2]],
    weights: &[[MaxPlus<i32>; 2]],
) {
    let rows = dst.len();
    let mut outcomes = [vec![MaxPlus(NEG); rows], vec![MaxPlus(NEG); rows]];
    for (touch, weights) in touches.iter().zip(weights) {
        // Both outcomes have the same length and progress.
        if k < touch[0].steps || (k == touch[0].steps && !touch[0].synthesis) {
            continue;
        }
        for ((out, e), &weight) in outcomes.iter_mut().zip(touch).zip(weights) {
            out.fill(MaxPlus(NEG));
            let start = (k - e.steps) * stride + e.child.0 * rows;
            relax_row(out, &past[start..start + rows], e.gain, weight);
        }
        let [normal, poor] = &outcomes;
        for ((v, a), b) in dst.iter_mut().zip(normal).zip(poor) {
            *v += MaxPlus(a.0.min(b.0));
        }
    }
}

struct PriceTable {
    price: Prices,
    /// `Prices::perfection` for each `perfection_index`.
    perfection: [MaxPlus<i32>; 4],
    /// The weights of `Graph::edges`.
    weights: Vec<Moves<MaxPlus<i32>>>,
    stride: usize,
    radius: i32,
    values: Vec<MaxPlus<i32>>,
}
impl PriceTable {
    // Every walk has at most horizon edges. Even after adding
    // positive rewards, an impossible cell stays below NEG / 2.
    fn safe_length(radius: i32, horizon: usize) -> bool {
        i64::from(radius) * (horizon as i64) < i64::from(-NEG) / 3
    }

    fn reservation_layers(end: usize, most: usize) -> usize {
        // Round only within the planned allowance.
        (end + 1).next_multiple_of(4).min(most).max(end + 1)
    }

    fn new(
        g: &Graph,
        horizon: usize,
        most: usize,
        price: Prices,
        stats: &mut Statistics,
    ) -> Option<Self> {
        let weights: Vec<_> = g
            .edges
            .iter()
            .map(|row| row.map(|e| price.value(e.term())))
            .collect();
        let radius = weights
            .iter()
            .flat_map(Moves::iter)
            .map(|v| v.0.abs())
            .max()?
            .max(price.tick);
        if !Self::safe_length(radius, horizon) {
            return None;
        }
        // Reserve address space up front on native platforms, touching
        // pages only as needed. On Wasm every reservation can grow linear
        // memory, so add space in blocks of four layers instead.
        let stride = g.size();
        let initial = if cfg!(target_family = "wasm") {
            1
        } else {
            most.min(horizon + 1)
        };
        let mut values = Vec::new();
        values
            .try_reserve_exact(stride.checked_mul(initial)?)
            .ok()?;
        values.resize(stride, MaxPlus(NEG));
        for row in values.chunks_exact_mut(g.relaxation.rows) {
            row[0] = MaxPlus(0);
        }
        stats.bound_states += g.edges.len();
        stats.bound_values += stride;
        let perfection = [0, 1, 2, 3].map(|index| {
            price.perfection(
                Effects::new()
                    .with_trained_perfection_available(index & 1 != 0)
                    .with_trained_perfection_active(index & 2 != 0),
            )
        });
        Some(Self {
            price,
            perfection,
            weights,
            stride,
            radius,
            values,
        })
    }

    #[cfg(test)]
    fn build(
        g: &Graph,
        horizon: usize,
        price: Prices,
        stop: &AtomicFlag,
    ) -> Result<Self, BoundError> {
        let mut stats = Statistics::default();
        let mut result =
            Self::new(g, horizon, horizon + 1, price, &mut stats).ok_or(BoundError::Unavailable)?;
        result.extend(g, horizon, horizon + 1, stop, &mut stats)?;
        Ok(result)
    }

    fn extend(
        &mut self,
        g: &Graph,
        end: usize,
        most: usize,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<(), BoundError> {
        let rows = g.relaxation.rows;
        let stride = self.stride;
        let first = self.values.len() / stride;
        if first > end {
            return Ok(());
        }
        if !Self::safe_length(self.radius, end) {
            return Err(BoundError::Unavailable);
        }
        let size = stride * (end + 1);
        if self.values.capacity() < size {
            let layers = Self::reservation_layers(end, most);
            self.values
                .try_reserve_exact(stride * layers - self.values.len())
                .map_err(|_| BoundError::Unavailable)?;
        }
        self.values.resize(size, MaxPlus(NEG));
        for k in first..=end {
            if stop.is_set() {
                return Err(BoundError::Interrupted);
            }
            let (past, rest) = self.values.split_at_mut(k * stride);
            let layer = &mut rest[..stride];
            layer
                .par_chunks_mut(rows)
                .enumerate()
                .for_each(|(id, dst)| {
                    if k > 1 {
                        let skip = (k - 1) * stride + g.tick[id].0 * rows;
                        let src = &past[skip..skip + rows];
                        for (v, u) in dst.iter_mut().zip(src) {
                            *v = *u * MaxPlus(self.price.tick);
                        }
                    }
                    let (edges, weights) = (&g.edges[id], &self.weights[id]);
                    for (e, &weight) in edges.single.iter().zip(&weights.single) {
                        // Even a zero demand requires an actual finishing synthesis.
                        if k < e.steps || (k == e.steps && !e.synthesis) {
                            continue;
                        }
                        let start = (k - e.steps) * stride + e.child.0 * rows;
                        relax_row(dst, &past[start..start + rows], e.gain, weight);
                    }
                    // This is empty in normal mode.
                    if !edges.either.is_empty() {
                        relax_either(dst, past, stride, k, &edges.either, &weights.either);
                    }
                });
            stats.bound_states += g.edges.len();
            stats.bound_values += layer.len();
        }
        Ok(())
    }

    fn credit(&self, state: SimulationState, k: usize) -> MaxPlus<i32> {
        // At the domain limits, CP contributes at most 2000 * 100_000
        // and durability at most (20 + 1 + 8 + 4) * 1_000_000.
        self.price.value(budget(state, k)) * self.perfection[perfection_index(state.effects)]
    }

    fn upper(&self, s: SimulationState, k: usize, pos: usize) -> i32 {
        let v = self.values[k * self.stride + pos];
        if v.0 < NEG / 2 {
            return NEG;
        }
        (v * self.credit(s, k)).0
    }

    // Differentiate only along a maximizing walk. A tie supplies a valid
    // supporting plane regardless of which maximizing successor we take.
    fn witness(&self, g: &Graph, root: SimulationState, k: usize, mut p: usize) -> Option<Term> {
        let v = self.upper(root, k, p);
        if v == NEG {
            return None;
        }
        let mut term = budget(root, k);
        let mut id = 0;
        let mut left = k;
        while left > 0 {
            let val = self.values[left * self.stride + id * g.relaxation.rows + p];
            if left > 1
                && val
                    == self.values[(left - 1) * self.stride + g.tick[id].0 * g.relaxation.rows + p]
                        * MaxPlus(self.price.tick)
            {
                NodeId(id) = g.tick[id];
                left -= 1;
                term *= T;
                continue;
            }
            let value = |e: &Edge, weight| {
                if e.steps > left || (e.steps == left && !e.synthesis) {
                    return None;
                }
                let i = e.child.0 * g.relaxation.rows + p.saturating_sub(e.gain);
                Some(self.values[(left - e.steps) * self.stride + i] * weight)
            };
            let (edges, weights) = (&g.edges[id], &self.weights[id]);
            let single = edges.single.iter().zip(&weights.single);
            // The smaller outcome of a touch attains its value.
            let either = edges.either.iter().zip(&weights.either);
            let either = either.filter_map(|(touch, weights)| {
                touch
                    .iter()
                    .zip(weights)
                    .min_by_key(|&(e, &weight)| value(e, weight).map(|v| v.0))
            });
            let (e, _) = single
                .chain(either)
                .find(|&(e, &weight)| value(e, weight) == Some(val))
                .expect("attaining predecessor");
            NodeId(id) = e.child;
            p = p.saturating_sub(e.gain);
            left -= e.steps;
            term *= e.term();
        }
        assert_eq!(p, 0);
        assert_eq!(
            term.eval(self.price.coordinates().map(i64::from), i64::from(UNIT))
                * MaxPlus(i64::from(self.price.perfection(root.effects).0)),
            MaxPlus(i64::from(v))
        );
        Some(term)
    }
}
pub(super) struct Bound {
    prices: PriceTables,
    progress: usize,
    quality: u16,
    pub(super) candidate_lengths: RangeInclusive<u8>,
}

impl Bound {
    pub(super) fn layer_size(&self) -> usize {
        self.prices.g.size()
    }

    pub(super) fn axis(&self) -> Axis {
        self.prices.g.relaxation.axis
    }

    pub(super) fn build(
        query: &Query<'_>,
        axis: Axis,
        stats: &mut Statistics,
    ) -> Result<Self, BoundError> {
        let settings = query.settings();
        let stop = query.stop();
        let sim = &settings.simulator_settings;
        let progress = usize::from(sim.max_progress);
        // The best three prices are where up to four cuts meet, and each table
        // supplies one cut. Without room for four, merge the states that differ
        // only in Heart and Soul and charge a price for its use instead.
        let exact = match Graph::compile(settings, axis, true, stop) {
            Err(GraphError::Interrupted) => return Err(BoundError::Interrupted),
            graph => graph.ok().and_then(|g| {
                let plan = PricePlan::for_graph(&g)?;
                (plan.price_limit(usize::from(DEFAULT_HORIZON)) >= 4).then_some((g, plan))
            }),
        };
        let (g, plan) = match exact {
            Some(exact) => exact,
            None => {
                let g = Graph::compile(settings, axis, false, stop)?;
                let plan = PricePlan::for_graph(&g).ok_or(BoundError::Unavailable)?;
                (g, plan)
            }
        };
        let (p, reward) = g
            .relaxation
            .project(progress as i32, sim.max_quality.into());
        let p = p as usize;
        let mut horizon = usize::from(DEFAULT_HORIZON);
        let domain = PriceDomain::new(sim, g.relaxation.exact_heart);
        let root = SimulationState::new(sim);
        let quality = sim.max_quality;
        let target = reward * UNIT;
        let mut prices = PriceTables {
            g,
            plan,
            tables: Vec::with_capacity(plan.price_limit(horizon)),
        };
        let mut price = Prices::default();
        let mut current = 1;
        while !prices.full(current) {
            if prices.add(horizon, current, price, stats).is_none() {
                break;
            }
            // A length excluded at any price never becomes feasible again.
            // Only the first surviving length supplies the next price cuts.
            let upper = loop {
                let mut ceiling = i32::MAX;
                // Later prices are usually tighter. Tables skipped here are
                // extended once a length survives.
                prices.extend_to(current, stop, stats, |table| {
                    ceiling = ceiling.min(table.upper(root, current, p));
                    ceiling >= target
                })?;
                if ceiling >= target {
                    break ceiling;
                }
                current += 1;
                if current > horizon {
                    // Search cannot extend an envelope that never admitted a
                    // length. Keep the exclusions and continue at the next one.
                    if horizon != usize::from(DEFAULT_HORIZON) {
                        return Err(BoundError::Unavailable);
                    }
                    let limit = plan.price_limit(horizon);
                    horizon = usize::from(plan.extended_horizon(limit));
                    if current > horizon {
                        return Err(BoundError::Unavailable);
                    }
                }
            };
            // Preserve price order, including ties between supporting cuts.
            let mut cuts = vec![PriceCut::default()];
            let mut insert = |term| {
                let cut = PriceCut::from(term);
                if !cuts.contains(&cut) {
                    cuts.push(cut);
                }
            };
            for table in &prices.tables {
                if let Some(term) = table.witness(&prices.g, root, current, p) {
                    if root.effects.trained_perfection_available() {
                        for choice in term * optional_perfection() {
                            insert(choice);
                        }
                    } else {
                        insert(term);
                    }
                }
            }
            let (lo, den, next) = domain.lower(&cuts);
            let hi = i128::from(upper.max(0)) * i128::from(den);
            let gap = hi - i128::from(lo) * i128::from(UNIT);
            // In adversarial mode the value is not convex in the prices. The cuts still
            // propose prices, but `lo` can exceed the bound.
            debug_assert!(gap >= 0 || sim.adversarial);
            if gap <= i128::from(TOLERANCE) * i128::from(den) * i128::from(UNIT) {
                break;
            }
            let Some(next) = next else {
                break;
            };
            if prices.tables.iter().any(|table| table.price == next) {
                break;
            }
            price = next;
        }
        if prices.tables.is_empty() {
            return Err(BoundError::Unavailable);
        }
        // Spend at most one price across construction and search together.
        let last_candidate_length = if horizon == usize::from(DEFAULT_HORIZON) {
            plan.extended_horizon(prices.tables.len())
        } else {
            horizon as u8
        };
        Ok(Self {
            prices,
            progress,
            quality,
            candidate_lengths: current as u8..=last_candidate_length,
        })
    }

    pub(super) fn prepare<'a>(
        &'a mut self,
        horizon: u8,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<impl Iterator<Item = LayerBound<'a>> + use<'a>, BoundError> {
        // The first transition spends at least one step. No live successor
        // can ask for the whole horizon.
        self.prices
            .extend_to(usize::from(horizon - 1), stop, stats, |_| true)?;
        Ok((1..=horizon).rev().map(|remaining| LayerBound {
            bound: self,
            remaining,
        }))
    }
}

/// The bound for labels that have `remaining` steps left. `Bound::prepare` has extended the
/// tables to every shorter length.
#[derive(Clone, Copy)]
pub(super) struct LayerBound<'a> {
    bound: &'a Bound,
    remaining: u8,
}

/// The bound for a child of such a label.
#[derive(Clone, Copy)]
pub(super) struct ChildBound<'a> {
    bound: &'a Bound,
    steps_left: u8,
}

impl<'a> LayerBound<'a> {
    pub(super) fn layer_size(self) -> usize {
        self.bound.layer_size()
    }

    pub(super) fn axis(self) -> Axis {
        self.bound.axis()
    }

    /// Return `None` if fewer than `steps` steps are left.
    #[inline]
    pub(super) fn after(self, steps: NonZeroU8) -> Option<ChildBound<'a>> {
        Some(ChildBound {
            bound: self.bound,
            steps_left: self.remaining.checked_sub(steps.get())?,
        })
    }

    pub(super) fn locate(self, effects: Effects) -> Option<NodeId> {
        self.bound.prices.g.find(Node {
            effects,
            after_poor: false,
        })
    }

    /// Clear the bit of the action in `kept` for each state that the action ends, or that cannot
    /// finish after it. This checks only the newest table, which rejects most states.
    pub(super) fn reject(self, run: &mut [StateBlock], shared: &SharedAction<NodeId>) {
        let (Some(child), Some(change), Some(table)) = (
            self.after(shared.steps()),
            shared.change(),
            self.bound.prices.tables.last(),
        ) else {
            return;
        };
        let (Some(NodeId(id)), k @ 1..) = (change.place, usize::from(child.steps_left)) else {
            return;
        };
        let g = &self.bound.prices.g;
        let (grid, price) = (g.relaxation, table.price);
        let row = &table.values[k * table.stride + id * grid.rows..][..grid.rows];
        let empty = Node {
            effects: change.effects,
            after_poor: false,
        }
        .state(0, 0);
        let credit = table.credit(empty, k).0;
        let max_cp = i32::from(g.settings.max_cp());
        let progress_left = self.bound.progress as i32 - i32::from(change.progress);
        let progress_needed = progress_left - i32::from(g.muscle_memory(change.effects));
        let quality_needed = i32::from(self.bound.quality) - i32::from(change.quality);
        let (cp_change, durability_change) = (i32::from(change.cp), i32::from(change.durability));
        let max_durability_after = i32::from(change.max_durability_after);
        for block in run {
            // `||` or `&&` in these loops would stop the compiler from vectorizing them.
            let mut demand = [0; StateBlock::LEN];
            let mut surplus = [0; StateBlock::LEN];
            let mut slack = [0; StateBlock::LEN];
            for i in 0..StateBlock::LEN {
                let cp = block.cp[i] + cp_change;
                slack[i] = cp.min(progress_left - 1 - block.progress[i]);
                let durability =
                    (block.durability[i] + durability_change).clamp(0, max_durability_after);
                let progress = (progress_needed - block.progress[i]).max(0);
                let quality = (quality_needed - block.quality[i]).max(0);
                let reward;
                (demand[i], reward) = grid.project(progress, quality);
                surplus[i] =
                    credit + cp.min(max_cp) * price.cp + durability_units(durability) * price.dur
                        - reward * UNIT;
            }
            // This is a loop because the compiler does not always inline `array::map` here.
            let mut cells = [0; StateBlock::LEN];
            for (cell, demand) in cells.iter_mut().zip(demand) {
                *cell = row[demand as usize].0;
            }
            for i in 0..StateBlock::LEN {
                // The sum is negative for an unreachable cell, which holds about `NEG`.
                let rejected = slack[i].min(cells[i] + surplus[i]) < 0;
                block.kept[i] &= !(u64::from(rejected) << shared.index());
            }
        }
    }
}

impl ChildBound<'_> {
    #[inline]
    pub(super) fn steps_left(self) -> u8 {
        self.steps_left
    }

    /// Whether this is the end of the macro.
    #[inline]
    pub(super) fn is_end(self) -> bool {
        self.steps_left == 0
    }

    /// If `child` has a place, `LayerBound::reject` has already checked the newest table.
    #[inline]
    pub(super) fn may_finish_at_cap(self, child: Located<NodeId>) -> bool {
        let state = child.state();
        if let Some(node) = child.place() {
            debug_assert_eq!(state.unreliable_quality, 0);
            let earned = u32::from(state.quality);
            let Some((newest, older)) = self.bound.prices.tables.split_last() else {
                return true;
            };
            debug_assert!(self.may_reach(from_ref(newest), node, state, earned));
            return older.is_empty() || self.may_reach(older, node, state, earned);
        }
        let (normal, poor) = WorstCase::split(state);
        [Some(normal), poor].into_iter().flatten().all(|case| {
            self.bound
                .prices
                .g
                .find(case.node(state.effects))
                .is_none_or(|node| {
                    self.may_reach(&self.bound.prices.tables, node, state, case.earned())
                })
        })
    }

    #[inline(always)]
    fn may_reach(
        self,
        tables: &[PriceTable],
        NodeId(id): NodeId,
        state: SimulationState,
        earned: u32,
    ) -> bool {
        let k = usize::from(self.steps_left);
        let g = &self.bound.prices.g;
        let p = (self.bound.progress - usize::from(state.progress))
            .saturating_sub(usize::from(g.muscle_memory(state.effects)));
        let (demand, reward) = g.relaxation.project(
            p as i32,
            u32::from(self.bound.quality).saturating_sub(earned) as i32,
        );
        let pos = id * g.relaxation.rows + demand as usize;
        let target = reward * UNIT;
        tables
            .iter()
            .rev()
            .all(|table| table.upper(state, k, pos) >= target)
    }
}

#[cfg(test)]
mod tests;
