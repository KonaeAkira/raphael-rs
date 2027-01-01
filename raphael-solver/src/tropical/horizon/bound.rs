//! An upper bound on what a craft can still reach in a number of steps.
//!
//! The graph keeps the exact number of steps and the last action that adds progress. CP, spent
//! durability and the opportunity cost of a repair get separate prices instead of limits. So does each
//! use of Heart and Soul, which the graph allows repeatedly.
//!
//! Any legal suffix maps to a walk that covers both deficits. The minimum over all prices tightens the
//! bound. Only an evaluated price can rule out a suffix. The model and the tolerance below determine
//! whether another table is worth its time.
mod classes;

use super::{
    CapExcluded, CheckedSettings, DEFAULT_HORIZON, HorizonSettings, MAX_HORIZON, NODE_LIMIT,
    Statistics,
};
pub(super) use crate::tropical::view::horizon::Axis;
use crate::tropical::{
    TABLE_BYTES, Updates,
    bound_table::{BoundTable, Finished, FrozenBound},
    contour::PlannedBound,
    polyfill::{PERFECTION_UNITS, Repair},
    state_block::States,
    view::{self, Change, Counted, Craft, Edge, Losses, Setup, State, horizon::Terms},
};
use crate::{AtomicFlag, SolverException, actions::FULL_SEARCH_ACTIONS};
pub(super) use classes::Excluded;
use classes::{CapCheck, Classes};
use dp_tables::memory::{Buffer, MemoryBudget};
use dp_tables::{
    Bounds, BuildError, Graph, Growing, MoveStorage, Outcomes, Place, Points, Position, Refusal,
    Scratch, Shape,
};
use raphael_sim::*;
use std::{num::NonZeroU8, ops::RangeInclusive};
use tropical_algebra::{
    Binomial, MaxPlus, Monomial,
    number::Number,
    simplex::{Simplex, Solution, Unsolved},
};
use wide::{CmpGt, CmpLt, i32x8};

/// Less than the value of every walk. It stays negative with every credit.
const NO_WALK: i32 = -1_000_000_000;
const UNIT: i32 = 64;
/// A credit of this size keeps `NO_WALK` negative.
const LARGEST_CREDIT: i32 = -NO_WALK / 4;
/// The final action can overdraw this many units of durability.
const OVERDRAWN_UNITS: i32 = 1;
const MAXIMUM_PRICES: usize = 12;
/// A large search can keep this many tables, even if they take more than `TABLE_BYTES`. One
/// table is not enough, because the first one has only zero prices and excludes few states.
const LARGE_SEARCH_PRICES: usize = 3;
const TOLERANCE: i64 = 2;
/// The possible losses that the graph tells apart: none and any. The two cases of a state are then
/// that the last touch was Normal and that it was Poor.
const LOSSES: Losses = Losses::NONE_AND_ANY;
const NO_LOSS: u8 = 0;
const ANY_LOSS: u8 = 1;

#[derive(Debug)]
pub(super) enum BoundError {
    Interrupted,
    CapExcluded(CapExcluded),
    /// The settings do not support the bound, its table is too large or does not fit its
    /// types, or it excludes every length that Horizon tries. A search can continue without it.
    Unavailable,
}

/// Losing an optional table costs pruning power. Cancellation stops the search.
pub(super) fn optional<T>(table: Result<T, BuildError>) -> Result<Option<T>, SolverException> {
    match table {
        Ok(value) => Ok(Some(value)),
        Err(BuildError::NoWalk(_) | BuildError::Refused(_)) => Ok(None),
        Err(BuildError::Interrupted) => Err(SolverException::Interrupted),
    }
}

impl From<BuildError> for BoundError {
    fn from(error: BuildError) -> Self {
        match error {
            BuildError::Interrupted => Self::Interrupted,
            BuildError::NoWalk(_) | BuildError::Refused(_) => Self::Unavailable,
        }
    }
}

impl Axis {
    // Policy only. A horizon of fully traited Basic Synthesis under
    // Veneration supplies 1.8 base units per step before rounding.
    // For larger demands, take the smaller normalized axis as the demand.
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

/// What the graph and the lookups need to know about the craft.
struct Model {
    settings: CheckedSettings,
    terms: Terms,
}

impl Model {
    fn new(settings: CheckedSettings, axis: Axis) -> Self {
        let terms = Terms::new(&settings.simulator_settings, axis);
        Self { settings, terms }
    }

    /// The progress that a state with `effects` and no progress needs besides the bonus of Muscle
    /// Memory.
    #[inline]
    fn progress_needed(&self, effects: Effects) -> i32 {
        i32::from(self.settings.max_progress()) - self.terms.muscle_memory(effects)
    }
}

/// What a step changes besides the view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Way {
    reward: i32,
    cp: i16,
    units: i16,
    /// 1 for a step without an action. It pays for repairs and Trained Perfection.
    ticks: i8,
    heart_and_soul: i8,
    quick_innovation: i8,
    charges: i16,
}

impl view::Way for Way {
    const WAIT: Self = Self {
        reward: 0,
        cp: 0,
        units: 0,
        ticks: 1,
        heart_and_soul: 0,
        quick_innovation: 0,
        charges: 0,
    };
}

impl Way {
    fn new(change: &Change, terms: Terms) -> Self {
        let Change { before, after, .. } = *change;
        let more = |amount: fn(Effects) -> i16| amount(after) - amount(before);
        let progress = change.progress + terms.muscle_memory(after);
        let (_, reward) = terms.needs_and_reward(progress, change.quality);
        // With `backload_progress`, progress also takes Quick Innovation away. That is not a use.
        let quick_innovation = if change.progress > 0 {
            0
        } else {
            more(|e| e.quick_innovation_available().into())
        };
        Self {
            reward,
            cp: change.cp as i16,
            units: change.durability as i16,
            ticks: 0,
            heart_and_soul: more(|e| e.heart_and_soul_available().into()) as i8,
            quick_innovation: quick_innovation as i8,
            charges: more(|e| e.stellar_steady_hand_charges().into()),
        }
    }

    /// What the way spends and earns.
    fn term(self) -> Term {
        let powers = [
            self.cp.into(),
            self.units.into(),
            self.ticks.into(),
            self.heart_and_soul.into(),
        ];
        Term::new(self.reward, powers)
    }
}

// Powers are signed balances of CP, five-point durability units, ticks
// and uses of Heart and Soul.
type Term<N = i32> = Monomial<4, N>;
const C: Term = Term::variable(0);
const D: Term = Term::variable(1);
const T: Term = Term::variable(2);
const H: Term = Term::variable(3);

fn optional_perfection() -> Binomial<4> {
    Term::ONE + D.powi(PERFECTION_UNITS) / T
}

fn perfection_index(effects: Effects) -> usize {
    usize::from(effects.trained_perfection_available())
        | usize::from(effects.trained_perfection_active()) << 1
}

/// The part of `budget` that differs between states with the same effects.
#[derive(Clone, Copy)]
struct Resources<N> {
    cp: N,
    units: N,
}

/// `durability.div_ceil(5)`. This can be 1 too high from 43688, which only loosens a bound.
#[inline]
fn durability_units<N: Number>(durability: N) -> N {
    ((durability + 4) * 26215) >> 17
}

impl From<SimulationState> for Resources<i32> {
    fn from(state: SimulationState) -> Self {
        Self {
            cp: state.cp.into(),
            units: durability_units(state.durability.into()),
        }
    }
}

impl From<States> for Resources<i32x8> {
    #[inline]
    fn from(states: States) -> Self {
        Self {
            cp: states.cp,
            units: durability_units(states.durability),
        }
    }
}

impl<N: Number> Resources<N> {
    #[inline]
    fn term(self) -> Term<N> {
        let zero = N::splat(0);
        Monomial {
            coefficient: zero,
            powers: [self.cp, self.units, zero, zero],
        }
    }
}

/// The part of `budget` that states with the same effects have in common.
fn held(effects: Effects, k: u8) -> Term {
    // Manipulation cannot restore durability on the last action.
    let ticks = effects.manipulation().min(k.saturating_sub(1));
    D.powi(OVERDRAWN_UNITS + i32::from(ticks)) * H.powi(effects.heart_and_soul_available().into())
}

/// What a state can spend in `k` steps.
fn budget(state: SimulationState, k: u8) -> Term {
    Resources::from(state).term() * held(state.effects, k)
}

/// The graph of a craft, and what the tables with all prices have in common.
pub(super) struct PriceGraph {
    model: Model,
    pub(super) graph: Graph<State, Edge>,
    /// See `Edge::ways`.
    ways: Buffer<Way>,
    exact: Shape<State, Edge>,
    /// The shape if durability is free. Waste Not only saves durability and prevents some actions, so
    /// a state without it has every move of the state with it at the same price. Its value is an upper
    /// bound for both.
    free_durability: Shape<State, Edge>,
    /// The memory of these fields without the `NodeMap`.
    bytes: usize,
}

impl PriceGraph {
    pub(super) fn new(
        settings: CheckedSettings,
        axis: Axis,
        reward_in_exact_steps: super::RewardRule,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
    ) -> Result<Self, BuildError> {
        let sim = &settings.simulator_settings;
        let model = Model::new(settings, axis);
        let (target, _) = model.terms.root(sim);
        let target = u16::try_from(target).map_err(|_| Refusal::TooLarge)?;
        // A wait pays for these. `Prices::perfection` counts what Trained Perfection saves.
        let paid = [
            Action::Observe,
            Action::MasterMend,
            Action::ImmaculateMend,
            Action::Manipulation,
            Action::TrainedPerfection,
        ];
        let combos = FULL_SEARCH_ACTIONS.iter().map(|combo| combo.actions());
        let setup = Setup {
            settings: Settings {
                allowed_actions: sim.allowed_actions.remove(Action::TrainedPerfection),
                ..*sim
            },
            actions: combos
                .filter(|combo| !paid.iter().any(|&action| **combo == [action]))
                .collect(),
            losses: LOSSES,
        };
        let initial = Effects::initial(&setup.settings);
        let Counted { graph, ways } = Counted::explore(
            &setup,
            model.terms.base,
            NODE_LIMIT,
            memory,
            stop,
            |craft| model.terms.view(craft),
            &|buffs| Terms::source(buffs, initial),
            |change| Way::new(&change, model.terms),
        )?;
        let scratch = Scratch {
            bytes: TABLE_BYTES,
            stop,
        };
        let exact = reward_in_exact_steps(&graph, target)?
            .layout(&scratch)?
            .move_storage(MoveStorage::SharedShape)?;
        let free_durability = exact.stand_in(|node| State {
            buffs: node.buffs.with_waste_not(0),
            ..*node
        })?;
        Ok(Self {
            bytes: graph.bytes()
                + exact.cost_and_cover_bytes()
                + exact.bytes()
                + free_durability.bytes()
                + ways.bytes(),
            model,
            graph,
            ways,
            exact,
            free_durability,
        })
    }

    pub(super) fn for_prices(&self, price: Prices) -> &Shape<State, Edge> {
        if price.dur == 0 {
            &self.free_durability
        } else {
            &self.exact
        }
    }

    fn root(&self) -> State {
        let (&root, _) = self.graph.nodes().next().expect("a graph has a root");
        root
    }

    /// The number of moves if each way is a move of its own. A move with two outcomes counts twice.
    pub(super) fn way_count(&self) -> usize {
        let moves = self.graph.nodes().flat_map(|(_, moves)| moves);
        let counts = moves.map(|outcomes| match outcomes {
            Outcomes::Single((_, edge)) => edge.ways(&self.ways).len(),
            Outcomes::Worst(pair) => pair
                .map(|(_, edge)| edge.ways(&self.ways).len())
                .iter()
                .sum(),
        });
        counts.sum()
    }

    /// `None` if the graph does not have the node. This hashes the node.
    #[inline]
    fn find(&self, effects: Effects, loss: u8) -> Option<Places> {
        // `budget` counts the turns of Manipulation.
        let craft = Craft::empty(effects.with_manipulation(0));
        let node = self.graph.find(&State {
            buffs: self.model.terms.view(&craft).buffs,
            loss,
        })?;
        Some(Places {
            exact: self.exact.place(node)?,
            free_durability: self.free_durability.place(node)?,
        })
    }
}

/// Where the tables have a node.
#[derive(Clone, Copy)]
struct Places {
    exact: Place,
    free_durability: Place,
}

impl Places {
    #[inline]
    fn for_prices(self, price: Prices) -> Place {
        if price.dur == 0 {
            self.free_durability
        } else {
            self.exact
        }
    }
}

// Prices in units of 1/UNIT reward points. All pruning uses integers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(super) struct Prices {
    pub(super) cp: i32,
    pub(super) dur: i32,
    pub(super) tick: i32,
    pub(super) heart: i32,
}
impl Prices {
    fn coordinates(self) -> [i32; 4] {
        [self.cp, self.dur, self.tick, self.heart]
    }

    #[inline]
    fn value<N: Number>(self, term: Term<N>) -> MaxPlus<N> {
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

impl Prices {
    /// What a way earns.
    fn worth(self, way: Way) -> i32 {
        self.value(way.term()).0
    }
}

struct PriceDomain {
    /// The constraints that hold for the prices of every table.
    constraints: Simplex<4>,
    repairs: [Option<Repair>; 3],
    /// The most CP and durability units that `PriceTable::credit` counts.
    largest_budget: [i64; 2],
}
impl PriceDomain {
    fn new(sim: &Settings) -> Result<Self, Unsolved> {
        let repairs = Repair::options(sim);
        let mut constraints = Simplex::new();
        // A repair that restores at most m units for c CP requires
        // tick >= m * dur - c * cp. All prices are nonnegative.
        for r in repairs.into_iter().flatten() {
            constraints.forbid(D.powi(r.units) / (C.powi(r.cp) * T))?;
        }
        if !sim.is_action_allowed::<HeartAndSoul>() {
            constraints.forbid(H)?;
        }
        let full = Resources {
            cp: sim.max_cp.into(),
            units: durability_units(sim.max_durability.into()),
        };
        let most_held = held(Manipulation::EFFECT_SET_MASK, MAX_HORIZON);
        let largest = full.term() * most_held * D.powi(PERFECTION_UNITS);
        let [cp, units, ..] = largest.powers;
        Ok(Self {
            constraints,
            repairs,
            largest_budget: [cp.into(), units.into()],
        })
    }

    /// The prices of `solution`, rounded to `1 / UNIT`, or `None` if they are too large.
    fn prices(&self, solution: Solution<4>) -> Option<Prices> {
        let x = solution.prices;
        // `v * UNIT` always fits in `i128`, which makes formal verification easier.
        let den = i128::from(solution.denominator);
        let round = |v: i64| i32::try_from((i128::from(v) * i128::from(UNIT) + den / 2) / den).ok();
        let cp = round(x[0])?;
        let dur = round(x[1])?;
        let mut tick = round(x[2])?;
        let heart = round(x[3])?;
        if cp > 100_000 || dur > 1_000_000 || heart > 9_000_000 {
            return None;
        }
        let [max_cp, max_units] = self.largest_budget;
        let credit = i64::from(cp) * max_cp + i64::from(dur) * max_units;
        if credit > i64::from(LARGEST_CREDIT) {
            return None;
        }
        for r in self.repairs.into_iter().flatten() {
            let gain = i64::from(r.units) * i64::from(dur) - i64::from(r.cp) * i64::from(cp);
            tick = tick.max(i32::try_from(gain).ok()?);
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

    /// The least level that satisfies `constraints` and all `cuts`, and the prices that attain it.
    /// Outside adversarial mode, each cut is a lower bound on the reward.
    fn lower(&self, cuts: &[Term]) -> Result<Solution<4>, Unsolved> {
        let mut simplex = self.constraints.clone();
        for &cut in cuts {
            simplex.bound(cut)?;
        }
        Ok(simplex.solution())
    }
}
#[derive(Clone, Copy)]
struct PricePlan {
    /// How many lengths fit in the memory, over all tables.
    lengths: usize,
}

impl PricePlan {
    fn new(lengths: usize) -> Option<Self> {
        // Every price includes the length of zero.
        (lengths > usize::from(DEFAULT_HORIZON)).then_some(Self { lengths })
    }

    /// The plan for tables with the values of `shape` for each length.
    fn for_shape(shape: &Shape<State, Edge>) -> Option<Self> {
        let bytes = shape.cells_per_budget().saturating_mul(size_of::<i32>());
        Self::new(TABLE_BYTES / bytes)
    }

    // The number of prices whose tables all fit when they reach length `end`.
    fn price_limit(self, end: u8) -> usize {
        MAXIMUM_PRICES.min(self.lengths / (usize::from(end.max(DEFAULT_HORIZON)) + 1))
    }

    // Keep every original price through the default horizon. Beyond it, trade at most one price for
    // more lengths.
    fn extended_horizon(self, prices: usize) -> u8 {
        let keep = prices.saturating_sub(1).max(1);
        (self.lengths / keep - 1).min(usize::from(MAX_HORIZON)) as u8
    }
}

#[derive(Clone, Copy)]
struct Root {
    state: SimulationState,
    /// The start of the craft in a table.
    places: Places,
    /// The whole progress or quality of the craft.
    demand: i32,
    /// A table excludes a length if the value of the root is below this. In units of `1 / UNIT`.
    target: i32,
}

impl Root {
    fn upper(self, table: &PriceTable, k: u8) -> i32 {
        table.upper(self.state, k, self.places, self.demand)
    }
}

/// The cuts of the root at one length, also those of tables that were dropped since.
struct RootCuts {
    length: u8,
    terms: Vec<Term>,
}

impl RootCuts {
    fn new(length: u8) -> Self {
        Self {
            length,
            terms: Vec::new(),
        }
    }
}

/// The prices that attain `lower`, the least level that the cuts at `length` allow.
struct Proposal {
    length: u8,
    price: Prices,
    lower: Solution<4>,
}

// The tables share the lengths in `plan`. Tables are added, extended and
// dropped only here, so that they fit in the plan if there are more than `least_tables`.
pub(super) struct PriceTables {
    pub(super) graph: PriceGraph,
    root: Root,
    domain: PriceDomain,
    plan: PricePlan,
    /// The plan never drops tables if there are at most this many.
    least_tables: usize,
    pub(super) tables: Vec<PriceTable>,
}

impl PriceTables {
    fn new(graph: PriceGraph, plan: PricePlan) -> Result<Self, BoundError> {
        let model = &graph.model;
        let sim = &model.settings.simulator_settings;
        let (demand, reward) = model.terms.root(sim);
        Ok(Self {
            root: Root {
                state: SimulationState::new(sim),
                places: graph
                    .find(Effects::initial(sim), NO_LOSS)
                    .expect("the graph has its root"),
                demand,
                target: reward * UNIT,
            },
            domain: PriceDomain::new(sim).map_err(|Unsolved| BoundError::Unavailable)?,
            plan,
            least_tables: 0,
            tables: Vec::with_capacity(plan.price_limit(DEFAULT_HORIZON)),
            graph,
        })
    }

    fn limit(&self, end: u8) -> usize {
        self.plan.price_limit(end).max(self.least_tables)
    }

    fn full(&self, end: u8) -> bool {
        self.tables.len() >= self.limit(end)
    }

    /// Whether a table excludes the macros of length `k`.
    fn excludes(&self, k: u8) -> bool {
        (self.tables.iter()).any(|table| self.root.upper(table, k) < self.root.target)
    }

    /// Add the cuts of the tables to `cuts`, and return the prices that attain the least level that
    /// all of them allow. Return `None` if a table with these prices would lower the bound of the
    /// root by at most `TOLERANCE`, or if there cannot be a new table with these prices.
    fn propose(&mut self, cuts: &mut RootCuts) -> Option<Proposal> {
        let length = cuts.length;
        // Preserve price order, including ties between supporting cuts.
        for table in &mut self.tables {
            for &cut in table.cuts(&self.graph, self.root, length) {
                if !cuts.terms.contains(&cut) {
                    cuts.terms.push(cut);
                }
            }
        }
        let lower = self.domain.lower(&cuts.terms).ok()?;
        let tables = self.tables.iter();
        let upper = tables.map(|table| self.root.upper(table, length)).min()?;
        let den = i128::from(lower.denominator);
        let hi = i128::from(upper.max(0)) * den;
        let gap = hi - i128::from(lower.level) * i128::from(UNIT);
        // The value is not convex in the prices if a move has two outcomes. The cuts still
        // propose prices, but `lower` can exceed the bound.
        debug_assert!(gap >= 0 || self.graph.model.settings.simulator_settings.adversarial);
        if gap <= i128::from(TOLERANCE) * den * i128::from(UNIT) {
            return None;
        }
        let price = self.domain.prices(lower)?;
        (self.tables.iter().all(|table| table.price != price)).then_some(Proposal {
            length,
            price,
            lower,
        })
    }

    /// Add a table with the proposed prices for all lengths up to that of the proposal. If there are
    /// already `least_tables`, it replaces another one, but never the one that bounds the root
    /// best. Prefer a table whose cuts are all below the level of the proposal, because the level
    /// does not depend on them.
    fn replace(
        &mut self,
        proposal: &Proposal,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<(), BuildError> {
        let &Proposal {
            length,
            price,
            lower,
        } = proposal;
        let mut added = PriceTable::new(&self.graph, price)?;
        // Drop the old table before filling the new one, which can then use its memory.
        if self.tables.len() >= self.least_tables {
            let indices = 0..self.tables.len();
            let best = (indices.clone()).min_by_key(|&i| self.root.upper(&self.tables[i], length));
            let mut others = indices.filter(|&i| Some(i) != best);
            let slack = others.clone().find(|&i| {
                let cuts = self.tables[i].cuts(&self.graph, self.root, length);
                cuts.iter().all(|&cut| lower.is_slack(cut))
            });
            if let Some(dropped) = slack.or_else(|| others.next()) {
                self.tables.remove(dropped);
            }
        }
        added.extend(length, stop, stats)?;
        self.tables.push(added);
        Ok(())
    }

    /// The number of cell updates that fill a table for all lengths up to `k`. A table for free
    /// durability needs fewer.
    fn table_work(&self, k: u8) -> Updates {
        Updates(self.graph.exact.update_count(k.into()))
    }

    /// The number of cell updates that fill the tables as they are now.
    fn filled_work(&self) -> Updates {
        let tables = self.tables.iter();
        Updates(tables.map(|table| table.table.update_count()).sum())
    }

    fn newest_first(&self) -> impl Iterator<Item = &PriceTable> {
        self.tables.iter().rev()
    }

    fn add(&mut self, price: Prices) -> Result<(), BuildError> {
        self.tables.push(PriceTable::new(&self.graph, price)?);
        Ok(())
    }

    /// The memory without the `NodeMap`.
    fn bytes(&self) -> usize {
        let tables = self.tables.iter().map(|table| table.table.own_bytes());
        self.graph.bytes + tables.sum::<usize>()
    }

    /// Free the lengths above `end`. `extend_to` fills them again.
    fn shorten_to(&mut self, end: u8) {
        for table in &mut self.tables {
            table.table.shorten_to(end.into());
        }
    }

    /// Drop the oldest table, but keep the last one.
    fn drop_oldest(&mut self) -> Option<()> {
        (self.tables.len() > 1).then(|| {
            self.tables.remove(0);
        })
    }

    /// Extend all tables to length `end`. Drop the oldest ones if there is no memory for all.
    fn extend_all_to(
        &mut self,
        end: u8,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<(), BuildError> {
        loop {
            match self.extend_to(end, stop, stats, |_| true) {
                Err(error @ BuildError::Refused(Refusal::OutOfMemory)) => {
                    self.drop_oldest().ok_or(error)?;
                }
                result => return result,
            }
        }
    }

    // Extend the newest price first, for as long as `more` returns true.
    // Drop a price only when tables of this length do not all fit, starting
    // with the oldest. Until `replace` drops it, that is the table whose prices
    // are zero, which ignores CP and durability and excludes the fewest states.
    fn extend_to(
        &mut self,
        end: u8,
        stop: &AtomicFlag,
        stats: &mut Statistics,
        mut more: impl FnMut(&PriceTable) -> bool,
    ) -> Result<(), BuildError> {
        let excess = self.tables.len().saturating_sub(self.limit(end));
        self.tables.drain(..excess);
        for table in self.tables.iter_mut().rev() {
            table.extend(end, stop, stats)?;
            if !more(table) {
                break;
            }
        }
        Ok(())
    }
}

pub(super) struct PriceTable {
    pub(super) price: Prices,
    /// `Prices::perfection` for each `perfection_index`.
    perfection: [MaxPlus<i32>; 4],
    pub(super) table: Growing<State, Points>,
    /// The length of the last call of `cuts`, and its result.
    last_cuts: Option<(u8, Vec<Term>)>,
}

impl PriceTable {
    pub(super) fn new(graph: &PriceGraph, price: Prices) -> Result<Self, BuildError> {
        let shape = graph.for_prices(price);
        let plan = shape.earns(Points, |edge| {
            let worths = edge.ways(&graph.ways).iter().map(|&way| price.worth(way));
            worths.max().expect("every edge has a way") - UNIT * edge.less_value()
        })?;
        let mut perfection = [MaxPlus(0); 4];
        for (available, active) in [(false, false), (true, false), (false, true), (true, true)] {
            let effects = Effects::new()
                .with_trained_perfection_available(available)
                .with_trained_perfection_active(active);
            perfection[perfection_index(effects)] = price.perfection(effects);
        }
        Ok(Self {
            price,
            perfection,
            table: plan.into_growing()?,
            last_cuts: None,
        })
    }

    pub(super) fn extend(
        &mut self,
        end: u8,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<(), BuildError> {
        let filled = self.table.filled_cells();
        let result = self.table.extend_to(end.into(), stop);
        let added = self.table.filled_cells() - filled;
        stats.bound_values = stats.bound_values.saturating_add(added);
        result
    }

    /// The value of the budget and of Trained Perfection. The value of a product is the sum of the
    /// values of its factors, so the part that eight states have in common is evaluated once for
    /// all eight.
    #[inline]
    fn credit<N: Number>(&self, resources: Resources<N>, effects: Effects, k: u8) -> MaxPlus<N> {
        // `PriceDomain::prices` limits the part for CP and durability to `LARGEST_CREDIT`.
        let MaxPlus(common) =
            self.price.value(held(effects, k)) * self.perfection[perfection_index(effects)];
        self.price.value(resources.term()) * MaxPlus(N::splat(common))
    }

    /// The bounds of a node in a walk of `k` steps.
    #[inline]
    fn bounds(&self, k: u8, places: Places) -> Bounds<'_, Points> {
        let place = places.for_prices(self.price);
        self.table.row(place, k.into())
    }

    fn upper(&self, s: SimulationState, k: u8, places: Places, demand: i32) -> i32 {
        let value = self.bounds(k, places).bound(demand, NO_WALK);
        if value == NO_WALK {
            return NO_WALK;
        }
        (MaxPlus(value) * self.credit(s.into(), s.effects, k)).0
    }

    /// The terms of `witness`, without and with Trained Perfection if it is available.
    /// The table must be filled up to `k`.
    fn cuts(&mut self, graph: &PriceGraph, root: Root, k: u8) -> &[Term] {
        let cuts = match self.last_cuts.take() {
            Some((length, cuts)) if length == k => cuts,
            _ => match self.witness(graph, root, k) {
                Some(term) if root.state.effects.trained_perfection_available() => {
                    (term * optional_perfection()).into_iter().collect()
                }
                term => term.into_iter().collect(),
            },
        };
        &self.last_cuts.insert((k, cuts)).1
    }

    // Differentiate only along a maximizing walk. A tie supplies a valid supporting plane regardless
    // of which maximizing successor we take.
    fn witness(&self, graph: &PriceGraph, root: Root, k: u8) -> Option<Term> {
        let start = Position {
            node: graph.root(),
            budget: k.into(),
            demand: root.demand,
        };
        let walk = self.table.best_walk(start).ok()?;
        let edges = walk.edges(&graph.graph);
        let term = edges.fold(budget(root.state, k), |term, edge| {
            let ways = edge.ways(&graph.ways).iter();
            let best = ways.max_by_key(|&&way| self.price.worth(way));
            let way = best.expect("every edge has a way");
            term * way.term() * Term::new(-edge.less_value(), [0; 4])
        });
        assert_eq!(
            term.widen()
                .eval(self.price.coordinates().map(i64::from), i64::from(UNIT))
                * MaxPlus(i64::from(self.price.perfection(root.state.effects).0)),
            MaxPlus(i64::from(root.upper(self, k)))
        );
        Some(term)
    }
}

/// Whether a bound proves that no macro meets a requirement. The function that returns it says which
/// one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// No macro meets the requirement.
    Excluded,
    /// No proof was found, or finding one costs too much.
    Unknown,
}

pub(super) struct Bound {
    pub(super) prices: PriceTables,
    /// The cell updates that `choose_prices` has allowed for so far.
    chosen_work: Updates,
    /// Whether `build` stopped adding tables because of `enough`.
    pub(super) stopped_early: bool,
    pub(super) candidate_lengths: RangeInclusive<u8>,
}

impl Bound {
    pub(super) fn free_least_useful(&mut self) -> Option<()> {
        self.prices.drop_oldest()
    }

    pub(super) fn candidate_lengths(&self) -> impl Iterator<Item = NonZeroU8> + use<> {
        self.candidate_lengths.clone().filter_map(NonZeroU8::new)
    }

    /// The number of values for one length in a table where every node has its own values.
    pub(super) fn layer_size(&self) -> usize {
        self.prices.graph.exact.cells_per_budget()
    }

    pub(super) fn axis(&self) -> Axis {
        self.prices.graph.model.terms.axis
    }

    /// Stop adding tables once `enough` returns true for the number of cell updates that filled the
    /// tables so far.
    pub(super) fn build(
        settings: HorizonSettings,
        axis: Axis,
        reward_in_exact_steps: super::RewardRule,
        enough: impl Fn(Updates) -> bool,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Self, BoundError> {
        let graph = PriceGraph::new(*settings, axis, reward_in_exact_steps, memory, stop)?;
        let plan = PricePlan::for_shape(&graph.exact).ok_or(BoundError::Unavailable)?;
        let mut horizon = DEFAULT_HORIZON;
        let mut prices = PriceTables::new(graph, plan)?;
        let root = prices.root;
        let mut price = Prices::default();
        let mut current = 1;
        let mut stopped_early = false;
        let small_work =
            PlannedBound::small_work(&settings.simulator_settings, prices.graph.way_count());
        while !prices.full(current) {
            let first_price = prices.tables.is_empty();
            match prices.add(price) {
                Ok(()) => {}
                Err(BuildError::Interrupted) => return Err(BoundError::Interrupted),
                Err(_) => break,
            }
            // A length excluded at any price never becomes feasible again.
            // Only the first surviving length supplies the next price cuts.
            loop {
                let mut ceiling = i32::MAX;
                // Later prices are usually tighter. Tables skipped here are
                // extended once a length survives.
                prices.extend_to(current, stop, stats, |table| {
                    ceiling = ceiling.min(root.upper(table, current));
                    ceiling >= root.target
                })?;
                if ceiling >= root.target {
                    break;
                }
                current += 1;
                if current > horizon {
                    // The search cannot use a bound that excludes every length up to the
                    // horizon. Keep the exclusions and continue at the next length.
                    if horizon != DEFAULT_HORIZON {
                        return Err(BoundError::Unavailable);
                    }
                    let limit = plan.price_limit(horizon);
                    horizon = plan.extended_horizon(limit);
                    if current > horizon {
                        return Err(BoundError::Unavailable);
                    }
                }
            }
            let work = prices.filled_work();
            // `enough` can plan Contour's bound, which takes time too.
            if work > small_work && enough(work) {
                stopped_early = true;
                break;
            }
            let Some(proposal) = prices.propose(&mut RootCuts::new(current)) else {
                break;
            };
            price = proposal.price;
            // The first price is enough for easy crafts. For the others, check whether a macro of
            // any length can reach the cap before building more tables.
            if first_price {
                match Classes::new(&prices.graph).check_cap(stop) {
                    CapCheck::Excluded(proof) => {
                        let proof = settings.exclude_cap(proof).ok_or(BoundError::Unavailable)?;
                        return Err(BoundError::CapExcluded(proof));
                    }
                    CapCheck::Interrupted => return Err(BoundError::Interrupted),
                    CapCheck::Unknown => {}
                }
            }
        }
        if prices.tables.is_empty() {
            return Err(BoundError::Unavailable);
        }
        // Give up at most one of these prices for longer tables.
        let last_candidate_length = if horizon == DEFAULT_HORIZON {
            plan.extended_horizon(prices.tables.len())
        } else {
            horizon
        };
        Ok(Self {
            prices,
            chosen_work: Updates::default(),
            stopped_early,
            candidate_lengths: current..=last_candidate_length,
        })
    }

    /// Check whether a macro of `steps` steps can reach the cap.
    ///
    /// Add tables with the best prices for length `steps`, because the best prices depend on the
    /// length. Once there are `LARGE_SEARCH_PRICES` tables, each new table replaces an old one.
    /// Filling the new tables up to the lengths at which they are added takes at most
    /// `search_work` in the whole search.
    pub(super) fn choose_prices(
        &mut self,
        steps: NonZeroU8,
        search_work: Updates,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Verdict, SolverException> {
        let k = steps.get();
        let prices = &mut self.prices;
        let work = prices.table_work(k);
        let affordable = |Updates(chosen)| work.0 <= search_work.0.saturating_sub(chosen);
        if !affordable(self.chosen_work) {
            return Ok(Verdict::Unknown);
        }
        prices.least_tables = LARGE_SEARCH_PRICES;
        // If a bound is unavailable then the search can continue with the tables that are left.
        if optional(prices.extend_all_to(k, stop, stats))?.is_none() {
            return Ok(Verdict::Unknown);
        }
        let mut cuts = RootCuts::new(k);
        while !prices.excludes(k) {
            if !affordable(self.chosen_work) {
                return Ok(Verdict::Unknown);
            }
            let Some(proposal) = prices.propose(&mut cuts) else {
                return Ok(Verdict::Unknown);
            };
            self.chosen_work.0 += work.0;
            if optional(prices.replace(&proposal, stop, stats))?.is_none() {
                return Ok(Verdict::Unknown);
            }
        }
        Ok(Verdict::Excluded)
    }

    pub(super) fn prepare(
        &mut self,
        horizon: NonZeroU8,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<RemainingLayers<'_>, BuildError> {
        // The first transition spends at least one step. No live successor
        // can ask for the whole horizon.
        self.prices.extend_all_to(horizon.get() - 1, stop, stats)?;
        Ok(RemainingLayers {
            bound: self,
            remaining: horizon.get(),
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
    /// Free the part that this layer and the later ones do not read, then the oldest table.
    pub(super) fn free_least_useful(&mut self) -> Option<()> {
        let bytes = self.bound.prices.bytes();
        self.bound.prices.shorten_to(self.remaining);
        if self.bound.prices.bytes() < bytes {
            return Some(());
        }
        self.bound.free_least_useful()
    }

    /// `written_bytes` is the size of the labels of the earlier layers. If the tables take
    /// fewer bytes, free the part that this layer and the later ones do not read. If this search
    /// fails, the search for the next length fills that part again, which writes fewer than
    /// `written_bytes`.
    pub(super) fn next_layer(&mut self, written_bytes: usize) -> Option<LayerBound<'_>> {
        self.remaining = self.remaining.checked_sub(1)?;
        if written_bytes > self.bound.prices.bytes() {
            // A child of these labels has fewer than `remaining` steps left.
            self.bound.prices.shorten_to(self.remaining);
        }
        Some(self.current())
    }

    /// The bound that `next_layer` returned last, with the tables that are left.
    pub(super) fn current(&self) -> LayerBound<'_> {
        LayerBound {
            bound: self.bound,
            remaining: NonZeroU8::MIN.saturating_add(self.remaining),
        }
    }
}

/// The bound for labels that have `remaining` steps left. `Bound::prepare` has extended the
/// tables to every shorter length.
#[derive(Clone, Copy)]
pub(super) struct LayerBound<'a> {
    bound: &'a Bound,
    remaining: NonZeroU8,
}

/// A child of a label that a `LayerBound` is for.
pub(super) enum Child<'a> {
    /// No steps are left after this child.
    Last,
    Unfinished(ChildBound<'a>),
}

/// The bound for a child with steps left.
#[derive(Clone, Copy)]
pub(super) struct ChildBound<'a> {
    bound: &'a Bound,
    steps_left: NonZeroU8,
}

impl<'a> LayerBound<'a> {
    pub(super) fn layer_size(self) -> usize {
        self.bound.layer_size()
    }

    pub(super) fn axis(self) -> Axis {
        self.bound.axis()
    }

    pub(super) fn chosen_work(self) -> Updates {
        self.bound.chosen_work
    }

    /// Return `None` if fewer than `steps` steps are left.
    #[inline]
    pub(super) fn after(self, steps: NonZeroU8) -> Option<Child<'a>> {
        let left = self.remaining.get().checked_sub(steps.get())?;
        Some(NonZeroU8::new(left).map_or(Child::Last, |steps_left| {
            Child::Unfinished(ChildBound {
                bound: self.bound,
                steps_left,
            })
        }))
    }
}

/// The nodes for the two cases of the states with the same effects.
struct Cases {
    normal: Places,
    /// `None` if the graph has no node for the Poor case. Without adversarial mode that is always
    /// so.
    poor: Option<Places>,
}

impl Cases {
    /// Return `None` if the graph has no node for the Normal case.
    fn find(graph: &PriceGraph, effects: Effects) -> Option<Self> {
        Some(Self {
            normal: graph.find(effects, NO_LOSS)?,
            poor: (graph.model.settings.simulator_settings.adversarial)
                .then(|| graph.find(effects, ANY_LOSS))
                .flatten(),
        })
    }

    /// The smaller value of the cases of each state. `value` gets the quality that the case has
    /// earned, and is negative if the case excludes the state. The cases are those of
    /// `Losses::cases` for `LOSSES`.
    #[inline]
    fn least(&self, states: &States, value: impl Fn(Places, i32x8) -> i32x8) -> i32x8 {
        let normal = value(self.normal, states.quality + states.unreliable_quality);
        let Some(poor) = self.poor else {
            return normal;
        };
        let has_poor = states.unreliable_quality.simd_gt(i32x8::ZERO);
        let excluded = normal.simd_lt(i32x8::ZERO);
        if !(has_poor & !excluded).any() {
            return normal;
        }
        has_poor.blend(normal.min(value(poor, states.quality)), normal)
    }
}

pub(super) struct Frozen<'a> {
    child: ChildBound<'a>,
    nodes: Cases,
    effects: Effects,
    /// The progress that a state without progress needs besides the bonus of Muscle Memory.
    progress_needed: i32,
}

impl<'a> BoundTable for LayerBound<'a> {
    type Frozen = Frozen<'a>;

    fn freeze(self, effects: Effects, steps: NonZeroU8) -> Option<Frozen<'a>> {
        let Child::Unfinished(child) = self.after(steps)? else {
            return None;
        };
        let graph = &self.bound.prices.graph;
        Some(Frozen {
            child,
            nodes: Cases::find(graph, effects)?,
            effects,
            progress_needed: graph.model.progress_needed(effects),
        })
    }
}

impl FrozenBound for Frozen<'_> {
    /// `freeze` returns `None` if no steps are left, so a finished child is too short.
    const FINISHED: Finished = Finished::Drop;

    /// Negative if a table excludes the state. Otherwise the smallest difference between the value
    /// of a table and the reward that is still needed, in units of `1 / UNIT`.
    #[inline]
    fn upper(&self, states: States) -> i32x8 {
        let ChildBound { bound, steps_left } = self.child;
        let model = &bound.prices.graph.model;
        let k = steps_left.get();
        let quality = i32x8::splat(model.settings.max_quality().into());
        let progress = (i32x8::splat(self.progress_needed) - states.progress).at_least(0);
        let resources = Resources::from(states);
        self.nodes.least(&states, |places, earned| {
            let (demand, reward) = (model.terms).project(progress, (quality - earned).at_least(0));
            let demand = demand.to_array();
            let target = reward * UNIT;
            let mut excess = i32x8::MAX;
            for table in bound.prices.newest_first() {
                let bounds = table.bounds(k, places);
                let values = i32x8::new(bounds.cells_x8(demand));
                let MaxPlus(upper) = MaxPlus(values) * table.credit(resources, self.effects, k);
                excess = excess.min(upper - target);
                if excess.simd_lt(i32x8::ZERO).all() {
                    break;
                }
            }
            excess
        })
    }
}

impl ChildBound<'_> {
    #[inline]
    pub(super) fn steps_left(self) -> NonZeroU8 {
        self.steps_left
    }

    /// Whether every table allows a macro through `state` that reaches the cap.
    #[inline]
    pub(super) fn allows(self, state: SimulationState) -> bool {
        let graph = &self.bound.prices.graph;
        let allows = |(loss, more): (u8, i32)| {
            (graph.find(state.effects, loss)).is_none_or(|places| {
                self.places_allow(places, state, i32::from(state.quality) + more)
            })
        };
        let [a, b] = LOSSES.cases(state.unreliable_quality);
        allows(a) && (a == b || allows(b))
    }

    #[inline]
    fn places_allow(self, places: Places, state: SimulationState, earned: i32) -> bool {
        let k = self.steps_left.get();
        let model = &self.bound.prices.graph.model;
        let progress = model.progress_needed(state.effects) - i32::from(state.progress);
        let (demand, reward) = model.terms.project(
            progress.max(0),
            (i32::from(model.settings.max_quality()) - earned).max(0),
        );
        (self.bound.prices.newest_first())
            .all(|table| table.upper(state, k, places, demand) >= reward * UNIT)
    }
}

#[cfg(test)]
mod tests;
