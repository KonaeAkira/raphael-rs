//! The tables of Contour.
use super::{
    Amounts, Craft, Losses, MOST_LOSSES, ReducedState, Steps, Template, Weights,
    explore::{Explorer, Setup},
    numbers,
    pooled::{NODE_LIMIT, PooledEdge},
    round_up, weigh,
};
use crate::tropical::{
    bound_table::{Finished, FrozenBound},
    state_block::States,
};
use dp_tables::{
    AtomicFlag, BuildError, Capped, Estimate, Graph, Place, Plan, Position, Recurrence, Refusal,
    Scratch, Table as Filled, memory::MemoryBudget,
};
use raphael_sim::{Effects, Settings, SimulationState};
use std::num::NonZeroUsize;
use tropical_algebra::number::Number;
use wide::{CmpGt, CmpLt, i32x8};

pub(in crate::tropical) type QualityRule =
    fn(
        &Graph<Template, PooledEdge>,
        u16,
        i32,
    ) -> Result<Recurrence<Template, PooledEdge>, BuildError>;

/// The graph with its budgets. The tables of all progress steps use the same one.
pub struct Merged<'g, V> {
    explorer: Explorer<'g, V>,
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

/// More steps than any craft takes, for a table that does not count them.
pub(super) const UNCOUNTED: i32 = 1000;

/// `steps_left` counts only for a table that counts steps.
pub(super) fn craft(settings: &Settings, state: &SimulationState, steps_left: i32) -> Craft {
    // Manipulation cannot restore durability on the last step.
    let turns = i32::from(state.effects.manipulation()).min((steps_left - 1).max(0));
    Craft {
        buffs: state.effects.with_manipulation(0),
        cp: state.cp.into(),
        durability: i32::from(state.durability.div_ceil(5)) + 1 + turns,
        progress_left: i32::from(settings.max_progress) - i32::from(state.progress),
        quality: state.quality.into(),
        quality_left: i32::from(settings.max_quality) - i32::from(state.quality),
        steps_left,
    }
}

impl<'g, V: Fn(&Craft) -> ReducedState + Copy + Sync> Merged<'g, V> {
    pub fn new(
        setup: &'g Setup,
        reduce: V,
        budget_step: i32,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
        quality_with_cp_and_durability: QualityRule,
    ) -> Result<Self, BuildError> {
        let mut explorer = Explorer::new(setup, reduce);
        let settings = &setup.settings;
        let explored = explorer.explore(NODE_LIMIT, memory, stop, |explorer, node, sources| {
            explorer.moves(node, sources, budget_step)
        });
        let mut graph = explored?;
        // Only nodes that differ in their loss are often equal.
        if settings.adversarial {
            graph = graph.merge_equal()?;
        }
        let start = craft(settings, &SimulationState::new(settings), UNCOUNTED);
        let [pooled_cp, progress, _] = numbers(reduce(&start));
        let pooled_cp =
            u16::try_from(pooled_cp.div_euclid(budget_step)).map_err(|_| Refusal::TooLarge)?;
        let quality = quality_with_cp_and_durability(&graph, pooled_cp, progress)?
            .reach_group(|state| state.buffs.strip_quality_effects())?
            .node_order(|state| (state.loss, state.buffs.into_bits()))?;
        Ok(Self {
            explorer,
            budget_step,
            quality,
        })
    }

    /// Offer `accept` each whole table that fits in `bytes`, until it takes one. At most `most_shared`
    /// amounts of budget share their cells, and the first table shares none. `refusals` gets the
    /// reason for each table that is refused.
    pub fn whole_table<T>(
        &self,
        needs_step: i32,
        most_shared: NonZeroUsize,
        bytes: usize,
        stop: &AtomicFlag,
        refusals: &mut Vec<Refusal>,
        mut accept: impl FnMut(Planned<V>) -> Result<T, BuildError>,
    ) -> Result<Option<T>, BuildError> {
        let Explorer {
            setup,
            reduce,
            weights,
            ..
        } = self.explorer;
        let size = Steps {
            budget: self.budget_step,
            needs: needs_step,
        };
        let scratch = Scratch { bytes, stop };
        let cells = self.quality.layout_at(needs_step, &scratch)?;
        if cells.cell_bytes::<Capped>(most_shared)? > bytes {
            return Err(Refusal::TooLarge.into());
        }
        let cap = setup.settings.max_quality;
        let plan = cells.earns(Capped { cap }, |edge| edge.quality)?;
        for shared in (1..=most_shared.get()).filter_map(NonZeroUsize::new) {
            let cells = plan.clone().share_budgets(shared)?;
            let estimate = cells.estimate();
            if estimate.peak_bytes > bytes {
                refusals.push(Refusal::TooLarge);
                continue;
            }
            let planned = Planned {
                setup: setup.clone(),
                reduce,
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
pub fn accepted<T>(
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

pub type BoxedView = Box<dyn Fn(&Craft) -> ReducedState + Send + Sync>;

/// `Table` before it is filled.
pub struct Planned<V> {
    setup: Setup,
    reduce: V,
    weights: Weights,
    size: Steps,
    cells: Plan<Template, Capped>,
    estimate: Estimate,
}

impl<V: Fn(&Craft) -> ReducedState> Planned<V> {
    /// The same plan with a type that has a name.
    pub fn boxed(self) -> Planned<BoxedView>
    where
        V: Send + Sync + 'static,
    {
        Planned {
            setup: self.setup,
            reduce: Box::new(self.reduce),
            weights: self.weights,
            size: self.size,
            cells: self.cells,
            estimate: self.estimate,
        }
    }

    pub fn estimate(&self) -> Estimate {
        self.estimate
    }

    pub fn fill(self, stop: &AtomicFlag) -> Result<Table<V>, BuildError> {
        Ok(Table {
            setup: self.setup,
            reduce: self.reduce,
            weights: self.weights,
            size: self.size,
            cells: self.cells.reserve()?.fill(stop)?,
        })
    }
}

pub struct Table<V> {
    setup: Setup,
    reduce: V,
    weights: Weights,
    size: Steps,
    cells: Filled<Template, Capped>,
}

/// A table with everything that is the same for all crafts with some buffs.
pub struct Frozen<'t, V> {
    table: &'t Table<V>,
    /// The reduced state of a craft that has only the buffs.
    constants: [i32; 3],
    /// The place of each of `Setup::losses`, or `None` if the table does not have it.
    places: [Option<Place>; MOST_LOSSES],
    losses: Losses,
}

/// Less than every bound.
pub const NO_WALK: i32 = -1;

impl<V: Fn(&Craft) -> ReducedState> Table<V> {
    /// Return `None` if the table has no crafts with these buffs.
    pub fn freeze(&self, effects: Effects) -> Option<Frozen<'_, V>> {
        let settings = &self.setup.settings;
        // `craft` adds the turns of Manipulation to the durability.
        let craft = craft(settings, &SimulationState { effects, ..NOTHING }, UNCOUNTED);
        let reduced = (self.reduce)(&craft);
        let buffs = reduced.buffs;
        let node_map = self.cells.node_map();
        let losses = self.setup.losses;
        let mut places = [None; MOST_LOSSES];
        for (loss, place) in (0..losses.count as u8).zip(&mut places) {
            *place =
                (node_map.find(&Template { buffs, loss })).and_then(|node| self.cells.place(node));
        }
        places.iter().any(Option::is_some).then(|| Frozen {
            table: self,
            constants: numbers(reduced),
            places,
            losses,
        })
    }

    /// The most quality that the craft can finish with, at most the maximum, or `NO_WALK`.
    pub fn upper(&self, state: SimulationState) -> i32 {
        let Setup {
            settings, losses, ..
        } = &self.setup;
        let ReducedState {
            buffs,
            budget,
            needs,
            value,
        } = (self.reduce)(&craft(settings, &state, UNCOUNTED));
        let budget = budget.div_euclid(self.size.budget);
        let demand = round_up(needs, self.size.needs);
        let [a, b] = losses.cases(state.unreliable_quality);
        let read = |(loss, more): (u8, i32)| {
            let most = i32::from(settings.max_quality);
            let node = self.cells.find(&Template { buffs, loss });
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

impl<V: Fn(&Craft) -> ReducedState> FrozenBound for Frozen<'_, V> {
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
        let losses = states.unreliable_quality.to_array();
        i32x8::new(std::array::from_fn(|i| {
            let level = self.losses.level(losses[i]);
            let upper = read(i, self.places[level], 0);
            if i32::from(self.losses.values[level]) == losses[i] {
                return upper;
            }
            let more = losses[i] - i32::from(self.losses.values[level - 1]);
            upper.min(read(i, self.places[level - 1], more))
        }))
    }
}
