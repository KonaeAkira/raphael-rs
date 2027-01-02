//! One table of the bound: the graph, the plan, the filled cells and the lookups.
use super::{select::ColumnWidth, state::PooledTerms};
use crate::tropical::{
    bound_table::{Finished, FrozenBound},
    state_block::States,
    template_graph::{
        Amounts, Craft, MOST_UNRELIABLE_LEVELS, PooledEdge, ReducedState, Rounding, Setup,
        Template, UNCOUNTED, UnreliableLevels, Weights, numbers, pooled_graph, round_up, weigh,
    },
};
use dp_tables::{
    AtomicFlag, BuildError, Capped, Estimate, Graph, Place, Plan, Position, Recurrence, Refusal,
    Scratch, Table as Filled, memory::MemoryBudget,
};
use raphael_sim::{Effects, SimulationState};
use std::num::NonZeroUsize;
use tropical_algebra::number::Number;
use wide::{CmpGt, CmpLt, i32x8};

pub(in crate::tropical) type QualityRule =
    fn(
        &Graph<Template, PooledEdge>,
        u16,
        i32,
    ) -> Result<Recurrence<Template, PooledEdge>, BuildError>;

// The most amounts of budget that can share cells. A lookup can then round the budget up by almost
// all of them, so a table shares cells only if it does not fit otherwise.
// The limit was chosen by measuring 35 setups that need shared cells.
const MOST_SHARED: NonZeroUsize = NonZeroUsize::new(3).unwrap();

/// The graph with its budgets. The tables of all progress steps use the same one.
pub(super) struct Merged<'g> {
    setup: &'g Setup,
    terms: PooledTerms,
    weights: Weights,
    budget_step: i32,
    quality: Recurrence<Template, PooledEdge>,
}

const NOTHING: SimulationState = SimulationState {
    cp: 0,
    durability: 0,
    progress: 0,
    quality: 0,
    unreliable_quality: 0,
    effects: Effects::new(),
};

impl<'g> Merged<'g> {
    pub(super) fn new(
        setup: &'g Setup,
        terms: PooledTerms,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
        quality_with_cp_and_durability: QualityRule,
    ) -> Result<Self, BuildError> {
        let settings = &setup.settings;
        let budget_step = terms.budget_step();
        let (graph, weights) = pooled_graph(
            setup,
            |craft| terms.reduce(craft),
            budget_step,
            memory,
            stop,
        )?;
        let start = Craft::from_simulation(settings, &SimulationState::new(settings), UNCOUNTED);
        let [pooled_cp, progress, _] = numbers(terms.reduce(&start));
        let pooled_cp =
            u16::try_from(pooled_cp.div_euclid(budget_step)).map_err(|_| Refusal::TooLarge)?;
        let quality = quality_with_cp_and_durability(&graph, pooled_cp, progress)?
            .reach_group(|state| state.buffs.strip_quality_effects())?
            .node_order(|state| (state.unreliable_level, state.buffs.into_bits()))?;
        Ok(Self {
            setup,
            terms,
            weights,
            budget_step,
            quality,
        })
    }

    /// Offer `accept` each whole table that fits in `bytes`, until it takes one. At most `MOST_SHARED`
    /// amounts of budget share their cells, and the first table shares none. `refusals` gets the
    /// reason for each table that is refused.
    pub(super) fn whole_table<T>(
        &self,
        needs_step: i32,
        width: ColumnWidth,
        bytes: usize,
        stop: &AtomicFlag,
        refusals: &mut Vec<Refusal>,
        mut accept: impl FnMut(TablePlan) -> Result<T, BuildError>,
    ) -> Result<Option<T>, BuildError> {
        let Self {
            setup,
            terms,
            weights,
            ..
        } = *self;
        let size = Rounding {
            budget: self.budget_step,
            needs: needs_step,
        };
        let scratch = Scratch { bytes, stop };
        let cells = self.quality.layout_at(needs_step, &scratch)?;
        if cells.cell_bytes::<Capped>(MOST_SHARED)? > bytes {
            return Err(Refusal::TooLarge.into());
        }
        let cap = setup.settings.max_quality;
        let plan = cells.earns(Capped { cap }, |edge| edge.quality)?;
        for shared in (1..=MOST_SHARED.get()).filter_map(NonZeroUsize::new) {
            let cells = plan.clone().share_budgets(shared)?;
            let estimate = cells.estimate();
            if estimate.peak_bytes > bytes {
                refusals.push(Refusal::TooLarge);
                continue;
            }
            let planned = TablePlan {
                width,
                setup: setup.clone(),
                terms,
                weights,
                size,
                cells,
                estimate,
            };
            if let Some(accepted) = accepted(accept(planned), refusals)? {
                return Ok(Some(accepted));
            }
        }
        Ok(None)
    }
}

/// `None` if the table is refused. Another one may still work, so `refusals` gets the reason.
pub(super) fn accepted<T>(
    result: Result<T, BuildError>,
    refusals: &mut Vec<Refusal>,
) -> Result<Option<T>, BuildError> {
    match result {
        Ok(accepted) => Ok(Some(accepted)),
        Err(BuildError::Refused(refusal)) => {
            refusals.push(refusal);
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// `Table` before it is filled.
pub(super) struct TablePlan {
    pub(super) width: ColumnWidth,
    setup: Setup,
    terms: PooledTerms,
    weights: Weights,
    size: Rounding,
    cells: Plan<Template, Capped>,
    estimate: Estimate,
}

impl TablePlan {
    pub(super) fn estimate(&self) -> Estimate {
        self.estimate
    }

    pub(super) fn fill(self, stop: &AtomicFlag) -> Result<Table, BuildError> {
        Ok(Table {
            setup: self.setup,
            terms: self.terms,
            weights: self.weights,
            size: self.size,
            cells: self.cells.reserve()?.fill(stop)?,
        })
    }
}

pub(in crate::tropical) struct Table {
    setup: Setup,
    terms: PooledTerms,
    weights: Weights,
    size: Rounding,
    cells: Filled<Template, Capped>,
}

/// A table with everything that is the same for all crafts with some buffs.
pub(in crate::tropical) struct Frozen<'t> {
    table: &'t Table,
    /// The reduced state of a craft that has only the buffs.
    constants: [i32; 3],
    /// The place of each of `Setup::unreliable_levels`, or `None` if the table does not have it.
    places: [Option<Place>; MOST_UNRELIABLE_LEVELS],
    unreliable_levels: UnreliableLevels,
}

/// Less than every bound.
pub(super) const NO_WALK: i32 = -1;

impl Table {
    /// Return `None` if the table has no crafts with these buffs.
    pub(super) fn freeze(&self, effects: Effects) -> Option<Frozen<'_>> {
        let settings = &self.setup.settings;
        // `from_simulation` adds the turns of Manipulation to the durability.
        let craft =
            Craft::from_simulation(settings, &SimulationState { effects, ..NOTHING }, UNCOUNTED);
        let reduced = self.terms.reduce(&craft);
        let buffs = reduced.buffs;
        let node_map = self.cells.node_map();
        let unreliable_levels = self.setup.unreliable_levels;
        let mut places = [None; MOST_UNRELIABLE_LEVELS];
        for (unreliable_level, place) in (0..unreliable_levels.count as u8).zip(&mut places) {
            *place = (node_map.find(&Template {
                buffs,
                unreliable_level,
            }))
            .and_then(|node| self.cells.place(node));
        }
        places.iter().any(Option::is_some).then(|| Frozen {
            table: self,
            constants: numbers(reduced),
            places,
            unreliable_levels,
        })
    }

    /// The most quality that the craft can finish with, at most the maximum, or `NO_WALK`.
    pub(in crate::tropical::contour) fn upper(&self, state: SimulationState) -> i32 {
        let Setup {
            settings,
            unreliable_levels,
            ..
        } = &self.setup;
        let ReducedState {
            buffs,
            budget,
            needs,
            value,
        } = self
            .terms
            .reduce(&Craft::from_simulation(settings, &state, UNCOUNTED));
        let budget = budget.div_euclid(self.size.budget);
        let demand = round_up(needs, self.size.needs);
        let [a, b] = unreliable_levels.cases(state.unreliable_quality);
        let read = |(unreliable_level, more): (u8, i32)| {
            let most = i32::from(settings.max_quality);
            let node = self.cells.find(&Template {
                buffs,
                unreliable_level,
            });
            let Some(place) = node.and_then(|node| self.cells.place(node)) else {
                return most;
            };
            let position = Position {
                node: place,
                budget,
                demand,
            };
            match self.cells.bound_at(position, NO_WALK) {
                NO_WALK => NO_WALK,
                earns => most.min(value + more + earns),
            }
        };
        if a == b {
            read(a)
        } else {
            read(a).min(read(b))
        }
    }
}

impl FrozenBound for Frozen<'_> {
    const FINISHED: Finished = Finished::Keep;

    /// `Table::upper` for crafts with the buffs.
    #[inline]
    fn upper(&self, states: States) -> i32x8 {
        let Table {
            setup,
            weights,
            size,
            cells,
            ..
        } = self.table;
        let most = i32::from(setup.settings.max_quality);
        // The reduced state is linear in these amounts, and `constants` has the rest.
        let amounts = Amounts {
            cp: states.cp,
            // This is negative for a craft that cannot pay, and its bound is not used.
            durability: (states.durability.at_least(0) + 4).quotient(5),
            progress_left: -states.progress,
            quality: states.quality,
            quality_left: -states.quality,
            steps_left: i32x8::ZERO,
        };
        let weighed = weigh(weights, amounts);
        let [budget, needs, value] = std::array::from_fn(|k| weighed[k] + self.constants[k]);
        let is_dead = budget.simd_lt(i32x8::ZERO);
        let budget = budget.at_least(0).quotient(size.budget);
        let budget = is_dead.blend(i32x8::splat(-1), budget).to_array();
        let demand = (needs.at_least(0) + (size.needs - 1))
            .quotient(size.needs)
            .to_array();
        if !states.unreliable_quality.simd_gt(i32x8::ZERO).any() {
            let Some(place) = self.places[0] else {
                return i32x8::splat(most);
            };
            let earns = i32x8::new(cells.upper8([place; 8], budget, demand, NO_WALK));
            let upper = (value + earns).min(i32x8::splat(most));
            return earns.simd_lt(i32x8::ZERO).blend(earns, upper);
        }
        let value = value.to_array();
        let read = |i: usize, place: Option<Place>, more: i32| {
            let Some(place) = place else {
                return most;
            };
            let position = Position {
                node: place,
                budget: budget[i],
                demand: demand[i],
            };
            match cells.bound_at(position, NO_WALK) {
                NO_WALK => NO_WALK,
                earns => most.min(value[i] + more + earns),
            }
        };
        let unreliable = states.unreliable_quality.to_array();
        i32x8::new(std::array::from_fn(|i| {
            let level = self.unreliable_levels.level(unreliable[i]);
            let upper = read(i, self.places[level], 0);
            if i32::from(self.unreliable_levels.values[level]) == unreliable[i] {
                return upper;
            }
            let more = unreliable[i] - i32::from(self.unreliable_levels.values[level - 1]);
            upper.min(read(i, self.places[level - 1], more))
        }))
    }
}
