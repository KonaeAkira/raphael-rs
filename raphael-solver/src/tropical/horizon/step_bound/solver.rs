//! The price tables, and how the bound is built from them.
use super::{
    buff_classes::{BuffClasses, MaxQualityCheck},
    prices::{NO_WALK, PriceDomain, Prices, Proposal, RootCuts, UNIT},
    remaining_steps::RemainingLayers,
    state::{Requirement, Resources, Term, budget, held, optional_perfection, perfection_index},
    template_graph::{AFTER_NORMAL, Edge, Places, TemplateGraph},
};
use crate::tropical::{
    CellUpdates, Statistics, TABLE_BYTES,
    contour::quality_bound::QualityBoundPlan,
    horizon::{DEFAULT_HORIZON, HorizonSettings, MAX_HORIZON, MaxQualityExcluded, RewardRule},
    template_graph::Template,
};
use crate::{AtomicFlag, SolverException};
use dp_tables::memory::MemoryBudget;
use dp_tables::{Bounds, BuildError, Growing, Points, Position, Refusal, Shape};
use raphael_sim::{Effects, SimulationState};
use std::{num::NonZeroU8, ops::RangeInclusive};
use tropical_algebra::{MaxPlus, number::Number, simplex::Unsolved};

const MAXIMUM_PRICES: usize = 12;
/// A large search can keep this many tables, even if they take more than `TABLE_BYTES`. One
/// table is not enough, because the first one has only zero prices and excludes few states.
const LARGE_SEARCH_PRICES: usize = 3;
const TOLERANCE: i64 = 2;

#[derive(Debug)]
pub enum BoundError {
    Interrupted,
    MaxQualityExcluded(MaxQualityExcluded),
    /// The settings do not support the bound, its table is too large or does not fit its
    /// types, or it excludes every length that Horizon tries. A search can continue without it.
    Unavailable,
}

/// Losing an optional table costs pruning power. Cancellation stops the search.
pub fn optional<T>(table: Result<T, BuildError>) -> Result<Option<T>, SolverException> {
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
    fn for_shape(shape: &Shape<Template, Edge>) -> Option<Self> {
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

    /// The last length to try once every length up to `horizon` is excluded, or `None` if the bound
    /// is of no use then.
    fn horizon_after(self, horizon: u8) -> Option<u8> {
        // The search cannot use a bound that excludes every length up to the
        // horizon. Keep the exclusions and continue at the next length.
        if horizon != DEFAULT_HORIZON {
            return None;
        }
        let limit = self.price_limit(horizon);
        let extended = self.extended_horizon(limit);
        (extended > horizon).then_some(extended)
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

// The tables share the lengths in `plan`. Tables are added, extended and
// dropped only here, so that they fit in the plan if there are more than `least_tables`.
pub(super) struct PriceTables {
    pub(super) graph: TemplateGraph,
    root: Root,
    domain: PriceDomain,
    plan: PricePlan,
    /// The plan never drops tables if there are at most this many.
    least_tables: usize,
    pub(super) tables: Vec<PriceTable>,
}

impl PriceTables {
    fn new(graph: TemplateGraph, plan: PricePlan) -> Result<Self, BoundError> {
        let model = &graph.model;
        let sim = &model.settings.simulator_settings;
        let (demand, reward) = model.terms.root(sim);
        Ok(Self {
            root: Root {
                state: SimulationState::new(sim),
                places: graph
                    .find(Effects::initial(sim), AFTER_NORMAL)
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
    fn table_work(&self, k: u8) -> CellUpdates {
        CellUpdates(self.graph.exact.update_count(k.into()))
    }

    /// The number of cell updates that fill the tables as they are now.
    fn filled_work(&self) -> CellUpdates {
        let tables = self.tables.iter();
        CellUpdates(tables.map(|table| table.table.update_count()).sum())
    }

    pub(super) fn newest_first(&self) -> impl Iterator<Item = &PriceTable> {
        self.tables.iter().rev()
    }

    fn add(&mut self, price: Prices) -> Result<(), BuildError> {
        self.tables.push(PriceTable::new(&self.graph, price)?);
        Ok(())
    }

    /// The memory without the `NodeMap`.
    pub(super) fn bytes(&self) -> usize {
        let tables = self.tables.iter().map(|table| table.table.own_bytes());
        self.graph.bytes + tables.sum::<usize>()
    }

    /// Free the lengths above `end`. `extend_to` fills them again.
    pub(super) fn shorten_to(&mut self, end: u8) {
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

    /// Whether a table excludes length `k`. This extends the tables to `k` until one does.
    fn check_length(
        &mut self,
        k: u8,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Verdict, BuildError> {
        let root = self.root;
        let mut ceiling = i32::MAX;
        // Later prices are usually tighter. Tables skipped here are
        // extended once a length survives.
        self.extend_to(k, stop, stats, |table| {
            ceiling = ceiling.min(root.upper(table, k));
            ceiling >= root.target
        })?;
        Ok(if ceiling >= root.target {
            Verdict::Unknown
        } else {
            Verdict::Excluded
        })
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
    pub(super) table: Growing<Template, Points>,
    /// The length of the last call of `cuts`, and its result.
    last_cuts: Option<(u8, Vec<Term>)>,
}

impl PriceTable {
    pub(super) fn new(graph: &TemplateGraph, price: Prices) -> Result<Self, BuildError> {
        let shape = graph.for_prices(price);
        let plan = shape.earns(Points, |edge| {
            let worths = edge
                .changes(&graph.changes)
                .iter()
                .map(|&change| price.worth(change));
            worths.max().expect("every edge has a change") - UNIT * edge.less_value()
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
    pub(super) fn credit<N: Number>(
        &self,
        resources: Resources<N>,
        effects: Effects,
        k: u8,
    ) -> MaxPlus<N> {
        // `PriceDomain::prices` limits the part for CP and durability to `LARGEST_CREDIT`.
        let MaxPlus(common) =
            self.price.value(held(effects, k)) * self.perfection[perfection_index(effects)];
        self.price.value(resources.term()) * MaxPlus(N::splat(common))
    }

    #[inline]
    pub(super) fn bounds(&self, k: u8, places: Places) -> Bounds<'_, Points> {
        let place = places.for_prices(self.price);
        self.table.row(place, k.into())
    }

    pub(super) fn upper(&self, s: SimulationState, k: u8, places: Places, demand: i32) -> i32 {
        let value = self.bounds(k, places).bound(demand, NO_WALK);
        if value == NO_WALK {
            return NO_WALK;
        }
        (MaxPlus(value) * self.credit(s.into(), s.effects, k)).0
    }

    /// The terms of `witness`, without and with Trained Perfection if it is available.
    /// The table must be filled up to `k`.
    fn cuts(&mut self, graph: &TemplateGraph, root: Root, k: u8) -> &[Term] {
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
    fn witness(&self, graph: &TemplateGraph, root: Root, k: u8) -> Option<Term> {
        let start = Position {
            node: graph.root(),
            budget: k.into(),
            demand: root.demand,
        };
        let walk = self.table.best_walk(start).ok()?;
        let edges = walk.edges(&graph.graph);
        let term = edges.fold(budget(root.state, k), |term, edge| {
            let changes = edge.changes(&graph.changes).iter();
            let best = changes.max_by_key(|&&change| self.price.worth(change));
            let change = best.expect("every edge has a change");
            term * change.term() * Term::new(-edge.less_value(), [0; 4])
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

/// Whether a bound proves that no macro meets a condition. The function that returns it says which
/// one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// No macro meets the condition.
    Excluded,
    /// No proof was found, or finding one costs too much.
    Unknown,
}

/// Return an error if no macro of any length can reach max quality.
fn check_max_quality(
    settings: HorizonSettings,
    graph: &TemplateGraph,
    stop: &AtomicFlag,
) -> Result<(), BoundError> {
    match BuffClasses::new(graph).prove_max_quality_unreachable(stop) {
        MaxQualityCheck::Excluded(proof) => {
            let proof = settings
                .exclude_max_quality(proof)
                .ok_or(BoundError::Unavailable)?;
            Err(BoundError::MaxQualityExcluded(proof))
        }
        MaxQualityCheck::Interrupted => Err(BoundError::Interrupted),
        MaxQualityCheck::Unknown => Ok(()),
    }
}

pub struct StepBound {
    pub(super) prices: PriceTables,
    /// The cell updates that `choose_prices` has allowed for so far.
    pub(super) chosen_work: CellUpdates,
    /// Whether `build` stopped adding tables because of `enough`.
    pub stopped_early: bool,
    pub candidate_lengths: RangeInclusive<u8>,
}

impl StepBound {
    pub fn free_least_useful(&mut self) -> Option<()> {
        self.prices.drop_oldest()
    }

    pub fn candidate_lengths(&self) -> impl Iterator<Item = NonZeroU8> + use<> {
        self.candidate_lengths.clone().filter_map(NonZeroU8::new)
    }

    /// The number of values for one length in a table where every node has its own values.
    pub fn layer_size(&self) -> usize {
        self.prices.graph.exact.cells_per_budget()
    }

    pub fn requirement(&self) -> Requirement {
        self.prices.graph.model.terms.requirement
    }

    /// Stop adding tables once `enough` returns true for the number of cell updates that filled the
    /// tables so far.
    pub fn build(
        settings: HorizonSettings,
        requirement: Requirement,
        reward_in_exact_steps: RewardRule,
        enough: impl Fn(CellUpdates) -> bool,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Self, BoundError> {
        let graph =
            TemplateGraph::new(*settings, requirement, reward_in_exact_steps, memory, stop)?;
        let plan = PricePlan::for_shape(&graph.exact).ok_or(BoundError::Unavailable)?;
        let mut horizon = DEFAULT_HORIZON;
        let mut prices = PriceTables::new(graph, plan)?;
        let mut price = Prices::default();
        let mut current = 1;
        let mut stopped_early = false;
        let small_work =
            QualityBoundPlan::small_work(&settings.simulator_settings, prices.graph.change_count());
        while !prices.full(current) {
            let first_price = prices.tables.is_empty();
            match prices.add(price) {
                Ok(()) => {}
                Err(BuildError::Interrupted) => return Err(BoundError::Interrupted),
                Err(_) => break,
            }
            // A length excluded at any price never becomes feasible again.
            // Only the first surviving length supplies the next price cuts.
            while prices.check_length(current, stop, stats)? == Verdict::Excluded {
                current += 1;
                if current > horizon {
                    horizon = plan.horizon_after(horizon).ok_or(BoundError::Unavailable)?;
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
            // any length can reach max quality before building more tables.
            if first_price {
                check_max_quality(settings, &prices.graph, stop)?;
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
            chosen_work: CellUpdates::default(),
            stopped_early,
            candidate_lengths: current..=last_candidate_length,
        })
    }

    /// Check whether a macro of `steps` steps can reach max quality, and add tables with the best
    /// prices for this length. Once there are `LARGE_SEARCH_PRICES` tables, each new one replaces
    /// an old one. Filling the new tables up to the lengths at which they are added takes at most
    /// `search_work` in the whole search.
    pub fn choose_prices(
        &mut self,
        steps: NonZeroU8,
        search_work: CellUpdates,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Verdict, SolverException> {
        let k = steps.get();
        let prices = &mut self.prices;
        let work = prices.table_work(k);
        let affordable = |CellUpdates(chosen)| work.0 <= search_work.0.saturating_sub(chosen);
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

    pub fn prepare(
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

#[cfg(test)]
mod tests;
