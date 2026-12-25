//! The relaxation keeps exact macro length and the last progress action.
//! CP, spent durability and the opportunity cost of a repair get separate prices.
//! So does each use of Heart and Soul, which the relaxation allows repeatedly.
//!
//! Any legal suffix maps to a walk covering both credited deficits.
//! Taking the minimum across all tested prices tightens the bound.
//! Only an evaluated price can rule out a suffix. The model and tolerance
//! below determine whether another table is worth constructing.
mod classes;
mod simplex;

use super::{
    CheckedSettings, DEFAULT_HORIZON, HorizonSettings, MAX_HORIZON, MAXIMUM_TABLE_BYTES,
    Statistics,
    length_table::{LengthTable, Shape},
};
use crate::AtomicFlag;
use crate::actions::ActionCombo;
use crate::tropical::{
    algebra::{self, Binomial, MaxPlus, Monomial},
    bound_table::{BoundTable, FrozenBound},
    graph::{self, BoundError, GraphError, Moves, Node, NodeId, Relaxation, Step, WorstCase},
    number::{Number, durability_units},
    shared_action::Child,
    state_block::StatesAfter,
};
use classes::Classes;
use raphael_sim::*;
use std::{num::NonZeroU8, ops::RangeInclusive, slice::from_ref};
use wide::i32x8;

const NEG: i32 = -1_000_000_000;
const UNIT: i32 = 64;
/// A credit of this size keeps the value of an impossible cell negative.
const LARGEST_CREDIT: i32 = -NEG / 4;
const W: usize = 4;
/// The final action can overdraw this many units of durability.
const OVERDRAWN_UNITS: i32 = 1;
/// The most units that one use of Manipulation restores.
const MANIPULATION_UNITS: i32 = 8;
/// The most units that Trained Perfection saves.
const PERFECTION_UNITS: i32 = 4;
const MAXIMUM_PRICES: usize = 12;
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
        let (demand, _) = grid.project(i32::from(sim.max_progress), sim.max_quality.into());
        grid.rows = (demand as usize + 1).next_multiple_of(W);
        grid
    }

    // Any completion must cover both deficits. On either axis the sum
    // of rounded gains covers the rounded sum. The other coordinate is
    // an integer reward, with prices applied only after this projection.
    #[inline(always)]
    fn project<N: Number>(self, progress: N, quality: N) -> (N, N) {
        let (amount, reward) = match self.axis {
            Axis::Progress => (progress, quality),
            Axis::Quality => (quality, progress),
        };
        let base = self.base as i32;
        ((amount * 20 + (base - 1)).quotient(base), reward)
    }
}

impl Relaxation for Grid {
    type Edge = Edge;
    const NODE_LIMIT: usize = super::NODE_LIMIT;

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
            limited: Limited::used_by(step.action),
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
    limited: Option<Limited>,
    reward: i32,
}

/// An action with a limited number of uses. No step uses two of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Limited {
    HeartAndSoul,
    QuickInnovation,
    SteadyHand,
}

impl Limited {
    fn used_by(action: ActionCombo) -> Option<Self> {
        action.actions().iter().find_map(|action| match action {
            Action::HeartAndSoul => Some(Self::HeartAndSoul),
            Action::QuickInnovation => Some(Self::QuickInnovation),
            Action::StellarSteadyHand => Some(Self::SteadyHand),
            _ => None,
        })
    }
}

// Powers are signed balances of CP, five-point durability units, ticks and
// uses of Heart and Soul.
type Term = Monomial<4>;
const D: Term = Term::variable(1);
const T: Term = Term::variable(2);

impl Edge {
    fn term(&self) -> Term {
        let heart = i32::from(self.limited == Some(Limited::HeartAndSoul));
        Term::new(self.reward, [-self.cp, -self.dur, 0, -heart])
    }
}

fn optional_perfection() -> Binomial<4> {
    Term::ONE + D.powi(PERFECTION_UNITS) / T
}

fn perfection_index(effects: Effects) -> usize {
    usize::from(effects.trained_perfection_available())
        | usize::from(effects.trained_perfection_active()) << 1
}

fn budget(state: SimulationState, k: usize) -> Term {
    // Manipulation cannot restore durability on the last action.
    let ticks = usize::from(state.effects.manipulation()).min(k.saturating_sub(1));
    let cap = durability_units(i32::from(state.durability)) + OVERDRAWN_UNITS + ticks as i32;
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
                e.limited,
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
    fn shape(&self) -> Shape {
        Shape {
            nodes: self.edges.len(),
            width: self.relaxation.rows,
        }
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
            self.value(D.powi(PERFECTION_UNITS))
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

/// The CP cost of each allowed repair and the most units that it restores.
fn repairs(sim: &Settings) -> impl Iterator<Item = (i32, i32)> {
    let units = i32::from(sim.max_durability.div_ceil(5).saturating_sub(1));
    [
        sim.is_action_allowed::<MasterMend>()
            .then_some((MasterMend::CP_COST, units.min(6))),
        sim.is_action_allowed::<Manipulation>()
            .then_some((Manipulation::CP_COST, MANIPULATION_UNITS)),
        sim.is_action_allowed::<ImmaculateMend>()
            .then_some((ImmaculateMend::CP_COST, units)),
    ]
    .into_iter()
    .flatten()
    .map(|(cp, units)| (cp.into(), units))
}

struct PriceDomain {
    // Require each inequality g·p <= 0.
    inequalities: Vec<PriceCut>,
    /// The most CP and durability units that `PriceTable::credit` counts.
    largest_budget: [i64; 2],
}
impl PriceDomain {
    fn new(sim: &Settings, exact_heart: bool) -> Self {
        let mut p = vec![[-1, 0, 0, 0], [0, -1, 0, 0], [0, 0, -1, 0], [0, 0, 0, -1]];
        // A repair that restores at most m units for c CP requires
        // tick >= m * dur - c * cp. All prices are nonnegative.
        p.extend(repairs(sim).map(|(cp, units)| [-i64::from(cp), units.into(), -1, 0]));
        if exact_heart {
            p.push([0, 0, 0, 1]);
        }
        Self {
            inequalities: p.into_iter().map(|g| PriceCut { q: 0, g }).collect(),
            largest_budget: [
                sim.max_cp.into(),
                i64::from(
                    durability_units(i32::from(sim.max_durability))
                        + OVERDRAWN_UNITS
                        + MANIPULATION_UNITS
                        + PERFECTION_UNITS,
                ),
            ],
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
        let [max_cp, max_units] = self.largest_budget;
        if i64::from(cp) * max_cp + i64::from(dur) * max_units > i64::from(LARGEST_CREDIT) {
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
        let bytes = g.shape().size()?.checked_mul(size_of::<MaxPlus<i32>>())?;
        Self::new(MAXIMUM_TABLE_BYTES / bytes)
    }

    // The number of prices whose tables all fit when they reach length `end`.
    fn price_limit(self, end: usize) -> usize {
        MAXIMUM_PRICES.min(self.layers / (end.max(usize::from(DEFAULT_HORIZON)) + 1))
    }

    // Keep every original price through the default horizon. Beyond it,
    // trade at most one price for additional length layers.
    fn extended_horizon(self, prices: usize) -> u8 {
        let keep = prices.saturating_sub(1).max(1);
        (self.layers / keep - 1).min(usize::from(MAX_HORIZON)) as u8
    }
}

// The tables share the layers in `plan`. Tables are added, extended and
// dropped only here, so that they always fit in the plan.
struct PriceTables {
    g: Graph,
    plan: PricePlan,
    tables: Vec<PriceTable>,
}

impl PriceTables {
    fn full(&self, end: usize) -> bool {
        self.tables.len() >= self.plan.price_limit(end)
    }

    fn add(&mut self, horizon: usize, price: Prices, stats: &mut Statistics) -> Option<()> {
        self.tables
            .push(PriceTable::new(&self.g, horizon, price, stats)?);
        Some(())
    }

    fn bytes(&self) -> usize {
        self.tables.iter().map(|table| table.values.bytes()).sum()
    }

    /// Free the lengths above `end`. `extend_to` fills them again.
    fn shorten_to(&mut self, end: usize) {
        for table in &mut self.tables {
            table.values.shorten_to(end);
        }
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
        for table in self.tables.iter_mut().rev() {
            table.extend(&self.g, end, stop, stats)?;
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
    past: &LengthTable<MaxPlus<i32>>,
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
            relax_row(out, past.row(k - e.steps, e.child), e.gain, weight);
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
    radius: i32,
    values: LengthTable<MaxPlus<i32>>,
}
impl PriceTable {
    // Every walk has at most horizon edges. Even after adding
    // positive rewards, an impossible cell stays below NEG / 2.
    fn safe_length(radius: i32, horizon: usize) -> bool {
        i64::from(radius) * (horizon as i64) < i64::from(-NEG) / 3
    }

    fn new(g: &Graph, horizon: usize, price: Prices, stats: &mut Statistics) -> Option<Self> {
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
        let mut values = LengthTable::new(g.shape())?;
        values
            .add(MaxPlus(NEG), |_, _, row| row[0] = MaxPlus(0))
            .ok()?;
        stats.bound_states += g.edges.len();
        stats.bound_values += values.size();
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
        let mut result = Self::new(g, horizon, price, &mut stats).ok_or(BoundError::Unavailable)?;
        result.extend(g, horizon, stop, &mut stats)?;
        Ok(result)
    }

    fn extend(
        &mut self,
        g: &Graph,
        end: usize,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<(), BoundError> {
        if !Self::safe_length(self.radius, end) {
            return Err(BoundError::Unavailable);
        }
        for k in self.values.count()..=end {
            if stop.is_set() {
                return Err(BoundError::Interrupted);
            }
            let fill = |past: &LengthTable<_>, NodeId(id), dst: &mut [_]| {
                if k > 1 {
                    let src = past.row(k - 1, g.tick[id]);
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
                    relax_row(dst, past.row(k - e.steps, e.child), e.gain, weight);
                }
                // This is empty in normal mode.
                if !edges.either.is_empty() {
                    relax_either(dst, past, k, &edges.either, &weights.either);
                }
            };
            self.values
                .add(MaxPlus(NEG), fill)
                .map_err(|_| BoundError::Unavailable)?;
            stats.bound_states += g.edges.len();
            stats.bound_values += self.values.size();
        }
        Ok(())
    }

    fn credit(&self, state: SimulationState, k: usize) -> MaxPlus<i32> {
        // `PriceDomain::prices` limits the part for CP and durability to `LARGEST_CREDIT`.
        self.price.value(budget(state, k)) * self.perfection[perfection_index(state.effects)]
    }

    fn upper(&self, s: SimulationState, k: usize, node: NodeId, p: usize) -> i32 {
        let v = self.values.row(k, node)[p];
        if v.0 < NEG / 2 {
            return NEG;
        }
        (v * self.credit(s, k)).0
    }

    // Differentiate only along a maximizing walk. A tie supplies a valid
    // supporting plane regardless of which maximizing successor we take.
    fn witness(&self, g: &Graph, root: SimulationState, k: usize, mut p: usize) -> Option<Term> {
        let v = self.upper(root, k, NodeId(0), p);
        if v == NEG {
            return None;
        }
        let mut term = budget(root, k);
        let mut id = 0;
        let mut left = k;
        while left > 0 {
            let val = self.values.row(left, NodeId(id))[p];
            if left > 1
                && val == self.values.row(left - 1, g.tick[id])[p] * MaxPlus(self.price.tick)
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
                let row = self.values.row(left - e.steps, e.child);
                Some(row[p.saturating_sub(e.gain)] * weight)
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
        (self.prices.tables.last()).map_or(0, |table| table.values.size())
    }

    pub(super) fn axis(&self) -> Axis {
        self.prices.g.relaxation.axis
    }

    pub(super) fn build(
        settings: HorizonSettings,
        axis: Axis,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Self, BoundError> {
        let sim = &settings.simulator_settings;
        let progress = usize::from(sim.max_progress);
        // The best three prices are where up to four cuts meet, and each table
        // supplies one cut. Without room for four, merge the states that differ
        // only in Heart and Soul and charge a price for its use instead.
        let exact = match Graph::compile(*settings, axis, true, stop) {
            Err(GraphError::Interrupted) => return Err(BoundError::Interrupted),
            graph => graph.ok().and_then(|g| {
                let plan = PricePlan::for_graph(&g)?;
                (plan.price_limit(usize::from(DEFAULT_HORIZON)) >= 4).then_some((g, plan))
            }),
        };
        let (g, plan) = match exact {
            Some(exact) => exact,
            None => {
                let g = Graph::compile(*settings, axis, false, stop)?;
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
            if prices.add(horizon, price, stats).is_none() {
                break;
            }
            // A length excluded at any price never becomes feasible again.
            // Only the first surviving length supplies the next price cuts.
            let upper = loop {
                let mut ceiling = i32::MAX;
                // Later prices are usually tighter. Tables skipped here are
                // extended once a length survives.
                prices.extend_to(current, stop, stats, |table| {
                    ceiling = ceiling.min(table.upper(root, current, NodeId(0), p));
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
            // The first price is enough for easy crafts. For the others, check whether any length
            // that Horizon tries can reach the cap before building more tables. If none can,
            // Contour solves the craft.
            if prices.tables.len() == 1
                && Classes::new(&prices.g).is_some_and(|classes| classes.exclude(p, reward, stop))
            {
                return Err(BoundError::Unavailable);
            }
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

    pub(super) fn prepare(
        &mut self,
        horizon: u8,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<RemainingLayers<'_>, BoundError> {
        // The first transition spends at least one step. No live successor
        // can ask for the whole horizon.
        self.prices
            .extend_to(usize::from(horizon - 1), stop, stats, |_| true)?;
        Ok(RemainingLayers {
            bound: self,
            remaining: horizon,
        })
    }
}

/// The bounds for the layers of one length, from the first layer to the last. The tables cover
/// every length below `remaining`, the number of steps left for the labels of the next layer.
pub(super) struct RemainingLayers<'a> {
    bound: &'a mut Bound,
    remaining: u8,
}

impl RemainingLayers<'_> {
    /// `written_bytes` is the size of the labels of the earlier layers. If the tables take
    /// fewer bytes, free the part that this layer and the later ones do not read. If this search
    /// fails, the search for the next length fills that part again, which writes fewer than
    /// `written_bytes`.
    pub(super) fn next_layer(&mut self, written_bytes: usize) -> Option<LayerBound<'_>> {
        let remaining = self.remaining;
        self.remaining = remaining.checked_sub(1)?;
        if written_bytes > self.bound.prices.bytes() {
            // A child of these labels has fewer than `remaining` steps left.
            self.bound.prices.shorten_to(self.remaining.into());
        }
        Some(LayerBound {
            bound: self.bound,
            remaining,
        })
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
}

/// What the newest price table needs besides the states after an action.
pub(super) struct Frozen<'a> {
    bound: &'a Bound,
    node: NodeId,
    price: Prices,
    credit: i32,
    /// The progress that a state without progress needs besides the bonus of Muscle Memory.
    progress_needed: i32,
    row: &'a [MaxPlus<i32>],
}

/// This checks only the newest table, which rejects most states.
impl<'a> BoundTable for LayerBound<'a> {
    type Frozen = Frozen<'a>;

    fn freeze(self, effects: Effects, steps: NonZeroU8) -> Option<Frozen<'a>> {
        let k @ 1.. = usize::from(self.after(steps)?.steps_left) else {
            return None;
        };
        let g = &self.bound.prices.g;
        let table = self.bound.prices.tables.last()?;
        let place = Node {
            effects,
            after_poor: false,
        };
        let node = g.find(place)?;
        Some(Frozen {
            bound: self.bound,
            node,
            price: table.price,
            credit: table.credit(place.state(0, 0), k).0,
            progress_needed: self.bound.progress as i32 - i32::from(g.muscle_memory(effects)),
            row: table.values.row(k, node),
        })
    }
}

impl FrozenBound for Frozen<'_> {
    /// The unit is `1 / UNIT` reward points. This is negative if a state cannot finish.
    #[inline(always)]
    fn upper(&self, states: StatesAfter) -> i32x8 {
        let quality = i32x8::splat(self.bound.quality.into());
        let (demand, reward) = self.bound.prices.g.relaxation.project(
            (i32x8::splat(self.progress_needed) - states.progress).at_least(0),
            (quality - states.quality).at_least(0),
        );
        let cells = demand.to_array().map(|demand| self.row[demand as usize].0);
        // The sum is negative for an unreachable cell, which holds about `NEG`.
        i32x8::new(cells) - reward * UNIT
            + states.cp * self.price.cp
            + durability_units(states.durability) * self.price.dur
            + self.credit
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

    /// If `child` has frozen values, `bound_table::expand` has already checked the newest table.
    #[inline]
    pub(super) fn may_finish_at_cap(self, child: Child<'_, Frozen<'_>>) -> bool {
        let state = child.state();
        if let Some(&Frozen { node, .. }) = child.frozen() {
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
        node: NodeId,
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
        let target = reward * UNIT;
        tables
            .iter()
            .rev()
            .all(|table| table.upper(state, k, node, demand as usize) >= target)
    }
}

#[cfg(test)]
mod tests;
