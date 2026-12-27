use std::num::{NonZero, NonZeroU8};

use crate::{
    SolverException, SolverSettings,
    macros::internal_error,
    utils::{self, ProgressScale, QualityCurve, QualityCurveBuilder},
};

use bump_scope::{BumpPool, BumpPoolGuard};
use raphael_sim::*;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use super::state::{ReducedState, ResourceUsage};

const MAX_PRICE_UPDATES: usize = 10;

pub type SolvedStates<'alloc> = FxHashMap<ReducedState, QualityCurve<'alloc, i32>>;

#[derive(Default, Debug, Clone, Copy)]
pub struct StepLbSolverStats {
    pub states: usize,
    pub values: usize,
}

/// Prices in units of Quality.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Prices {
    cp: i32,
    /// Price of 5 durability.
    durability: i32,
    /// The best score of any action that restores durability, or 0 for doing nothing.
    restoration_score: i32,
}

impl Prices {
    fn new(cp: i32, durability: i32, restorations: &[(u16, u16)]) -> Self {
        let restoration_score = (restorations.iter())
            .map(|&(cp_cost, restored)| i32::from(restored) * durability - i32::from(cp_cost) * cp)
            .fold(0, i32::max);
        Self {
            cp,
            durability,
            restoration_score,
        }
    }

    fn score(&self, usage: &ResourceUsage) -> i32 {
        usage.quality - usage.cp * self.cp - usage.durability * self.durability
            + usage.restoration_steps * self.restoration_score
    }

    /// The price of the resources that `state` has.
    fn credit(&self, state: &SimulationState, step_budget: NonZeroU8) -> i32 {
        // The last action can spend 5 durability more than what is left.
        let mut durability = i32::from(state.durability.div_ceil(5)) + 1;
        durability += i32::from(state.effects.manipulation().min(step_budget.get() - 1));
        let trained_perfection = if state.effects.trained_perfection_active() {
            4 * self.durability
        } else if state.effects.trained_perfection_available() {
            // The step to activate it does not restore durability.
            (4 * self.durability - self.restoration_score).max(0)
        } else {
            0
        };
        i32::from(state.cp) * self.cp + durability * self.durability + trained_perfection
    }
}

#[derive(Clone)]
struct StepLbSolverContext<'alloc> {
    allocator: &'alloc BumpPool,
    settings: SolverSettings,
    interrupt_signal: utils::AtomicFlag,
    initial_state: SimulationState,
    /// CP cost and restored units of 5 durability of each allowed action.
    restorations: Vec<(u16, u16)>,
    prices: Prices,
    largest_progress_increase: u16,
    scale: ProgressScale,
}

impl StepLbSolverContext<'_> {
    fn quality_upper_bound(
        &self,
        curve: &QualityCurve<i32>,
        state: &SimulationState,
        required_progress: u16,
        step_budget: NonZeroU8,
    ) -> Option<i32> {
        let score = curve.get(required_progress, &self.scale)?;
        Some(i32::from(state.quality) + score + self.prices.credit(state, step_budget))
    }
}

pub struct StepLbSolver<'alloc> {
    context: StepLbSolverContext<'alloc>,
    solved_states: SolvedStates<'alloc>,
    precomputed_budget: Option<u8>,
}

impl<'alloc> StepLbSolver<'alloc> {
    pub fn new(
        mut settings: SolverSettings,
        interrupt_signal: utils::AtomicFlag,
        allocator: &'alloc BumpPool,
    ) -> Self {
        let initial_state = SimulationState::new(&settings.simulator_settings);
        let restorations = restorations(&settings.simulator_settings);
        ReducedState::optimize_settings(&mut settings.simulator_settings);
        Self {
            context: StepLbSolverContext {
                allocator,
                settings,
                interrupt_signal,
                initial_state,
                restorations,
                prices: Prices::default(),
                largest_progress_increase: utils::maximum_muscle_memory_utilization(
                    &settings.simulator_settings,
                ),
                scale: ProgressScale::new(&settings),
            },
            solved_states: SolvedStates::default(),
            precomputed_budget: None,
        }
    }

    #[cfg(test)]
    pub fn set_prices(&mut self, cp: i32, durability: i32) {
        self.context.prices = Prices::new(cp, durability, &self.context.restorations);
    }

    /// Starts without prices and adjusts them to tighten the bound of the initial state.
    pub fn precompute(&mut self) -> Result<(), SolverException> {
        let initial_state = self.context.initial_state;
        let mut initial_step_lb = self.solve_step_lower_bound(initial_state, 0)?;
        let mut macros = Vec::new();
        for _ in 0..MAX_PRICE_UPDATES {
            let step_budget = NonZeroU8::new(initial_step_lb).unwrap();
            macros.extend(self.best_macro(step_budget));
            let prices = self.next_prices(&macros, step_budget);
            if prices == self.context.prices {
                break;
            }
            log::debug!("Step LB Solver: {prices:?} at {initial_step_lb} steps");
            self.context.prices = prices;
            self.solved_states.clear();
            initial_step_lb = self.solve_step_lower_bound(initial_state, initial_step_lb)?;
        }
        self.precomputed_budget = Some(initial_step_lb);
        Ok(())
    }

    /// Returns what a macro with the best score gains and spends.
    fn best_macro(&self, step_budget: NonZeroU8) -> Option<ResourceUsage> {
        let context = &self.context;
        let get = |state: ReducedState, missing_progress: u16| {
            (self.solved_states.get(&state)?).get(missing_progress, &context.scale)
        };
        let mut state =
            ReducedState::from_state(context.initial_state, step_budget, &context.settings);
        let mut missing_progress = context.settings.max_progress();
        let mut macro_usage = ResourceUsage::default();
        loop {
            let score = get(state, missing_progress)?;
            let (child, new_missing_progress, usage) = state
                .transitions(&context.settings)
                .find_map(|(steps, child, usage)| {
                    let missing_progress =
                        (context.scale).missing_after(missing_progress, child.progress);
                    let step_budget = state.steps_budget.get().checked_sub(steps)?;
                    let child = NonZeroU8::new(step_budget)
                        .filter(|_| !child.is_final(&context.settings.simulator_settings))
                        .map(|step_budget| {
                            ReducedState::from_state(child, step_budget, &context.settings)
                        });
                    let child_score = match child {
                        Some(child) => get(child, missing_progress)?,
                        None if missing_progress == 0 => 0,
                        None => return None,
                    };
                    (child_score + context.prices.score(&usage) == score).then_some((
                        child,
                        missing_progress,
                        usage,
                    ))
                })?;
            macro_usage += usage;
            missing_progress = new_missing_progress;
            match child {
                Some(child) => state = child,
                None => return Some(macro_usage),
            }
        }
    }

    /// Returns the prices for which the best of `macros` is as bad as possible.
    fn next_prices(&self, macros: &[ResourceUsage], step_budget: NonZeroU8) -> Prices {
        let context = &self.context;
        let base_quality = i32::from(context.settings.base_quality());
        (0..=200)
            .step_by(2)
            .flat_map(|cp| {
                (0..=2000)
                    .step_by(10)
                    .map(move |durability| (cp, durability))
            })
            .map(|(cp_permille, durability_permille)| {
                Prices::new(
                    cp_permille * base_quality / 1000,
                    durability_permille * base_quality / 1000,
                    &context.restorations,
                )
            })
            .min_by_key(|prices| {
                let best_score = macros.iter().map(|usage| prices.score(usage)).max();
                best_score.unwrap_or(0) + prices.credit(&context.initial_state, step_budget)
            })
            .unwrap_or_default()
    }

    /// Extends the precomputed state space so that all states reachable within `total_budget`
    /// steps from the initial state are solved.
    pub fn extend_precompute(&mut self, total_budget: u8) -> Result<(), SolverException> {
        let Some(precomputed_budget) = self.precomputed_budget else {
            return Ok(());
        };
        if precomputed_budget == u8::MAX || total_budget == u8::MAX {
            return Ok(());
        }
        for budget in precomputed_budget.saturating_add(1)..=total_budget {
            if self.context.interrupt_signal.is_set() {
                return Err(SolverException::Interrupted);
            }
            self.quality_upper_bound(self.context.initial_state, NonZeroU8::new(budget).unwrap())?;
            self.precomputed_budget = Some(budget);
        }
        Ok(())
    }

    /// Solves any states that are missing.
    pub fn solve_step_lower_bound(
        &mut self,
        state: SimulationState,
        hint: u8,
    ) -> Result<u8, SolverException> {
        if self.context.interrupt_signal.is_set() {
            return Err(SolverException::Interrupted);
        }
        if !state.effects.quality_actions_allowed()
            && state.quality < self.context.settings.max_quality()
        {
            return Ok(u8::MAX);
        }
        let mut hint = NonZeroU8::try_from(std::cmp::max(hint, 1)).unwrap();
        while self
            .quality_upper_bound(state, hint)?
            .is_none_or(|quality_ub| quality_ub < self.context.settings.max_quality().into())
        {
            match hint.checked_add(1) {
                Some(new_hint) => hint = new_hint,
                None => return Ok(u8::MAX),
            }
        }
        Ok(hint.get())
    }

    fn quality_upper_bound(
        &mut self,
        mut state: SimulationState,
        step_budget: NonZeroU8,
    ) -> Result<Option<i32>, SolverException> {
        let mut required_progress = self.context.settings.max_progress() - state.progress;
        if state.effects.muscle_memory() != 0 {
            // Assume MuscleMemory can be used to its max potential and remove the effect
            // to reduce the number of states that need to be solved.
            required_progress =
                required_progress.saturating_sub(self.context.largest_progress_increase);
            state.effects.set_muscle_memory(0);
        }
        let reduced_state = ReducedState::from_state(state, step_budget, &self.context.settings);
        let curve = if let Some(solution) = self.solved_states.get(&reduced_state).copied() {
            solution
        } else {
            solve_state_parallel(reduced_state, &self.context, &mut self.solved_states)?
        };
        Ok((self.context).quality_upper_bound(&curve, &state, required_progress, step_budget))
    }

    /// This function never solves any states. It only looks up already-solved states. In case a
    /// state is missing from the solved states, the current step budget is returned.
    pub fn step_lower_bound(
        &self,
        mut state: SimulationState,
        hint: u8,
    ) -> Result<u8, SolverException> {
        if self.context.interrupt_signal.is_set() {
            return Err(SolverException::Interrupted);
        }
        if !state.effects.quality_actions_allowed()
            && state.quality < self.context.settings.max_quality()
        {
            return Ok(u8::MAX);
        }
        let mut required_progress = self.context.settings.max_progress() - state.progress;
        if state.effects.muscle_memory() != 0 {
            // Assume MuscleMemory can be used to its max potential and remove the effect
            // to reduce the number of states that need to be solved.
            required_progress =
                required_progress.saturating_sub(self.context.largest_progress_increase);
            state.effects.set_muscle_memory(0);
        }
        let mut step_budget = NonZeroU8::try_from(std::cmp::max(hint, 1)).unwrap();
        loop {
            let reduced_state =
                ReducedState::from_state(state, step_budget, &self.context.settings);
            let Some(curve) = self.solved_states.get(&reduced_state) else {
                return Ok(step_budget.get());
            };
            let quality_ub =
                (self.context).quality_upper_bound(curve, &state, required_progress, step_budget);
            if quality_ub
                .is_some_and(|quality_ub| quality_ub >= self.context.settings.max_quality().into())
            {
                return Ok(step_budget.get());
            }
            match step_budget.checked_add(1) {
                Some(new_step_budget) => step_budget = new_step_budget,
                None => return Ok(u8::MAX),
            }
        }
    }

    pub fn runtime_stats(&self) -> StepLbSolverStats {
        StepLbSolverStats {
            states: self.solved_states.len(),
            values: self
                .solved_states
                .values()
                .map(|curve| curve.num_values(&self.context.scale))
                .sum(),
        }
    }
}

/// Sharded hash set for parallel deduplication of discovered states.
struct ShardedStateSet {
    shards: Vec<std::sync::Mutex<FxHashSet<ReducedState>>>,
}

impl ShardedStateSet {
    /// Must be a power of two.
    const NUM_SHARDS: usize = 256;

    fn new() -> Self {
        Self {
            shards: (0..Self::NUM_SHARDS)
                .map(|_| std::sync::Mutex::new(FxHashSet::default()))
                .collect(),
        }
    }

    /// Returns `true` if the state was not yet in the set.
    fn insert(&self, state: ReducedState) -> bool {
        use std::hash::{BuildHasher, Hasher};
        let mut hasher = rustc_hash::FxBuildHasher.build_hasher();
        std::hash::Hash::hash(&state, &mut hasher);
        // Need to remix the hash to avoid bucket collisions in the inner hash sets.
        let remixed = hasher.finish().wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let shard = (remixed >> (64 - Self::NUM_SHARDS.trailing_zeros())) as usize;
        self.shards[shard].lock().unwrap().insert(state)
    }
}

fn discover_unsolved_states_parallel(
    seed_state: ReducedState,
    settings: &SolverSettings,
    has_solution: impl Fn(ReducedState) -> bool + Sync,
) -> Vec<ReducedState> {
    let max_budget = usize::from(seed_state.steps_budget.get());
    let mut pending: Vec<Vec<ReducedState>> = vec![Vec::new(); max_budget + 1];
    let mut layers: Vec<Vec<ReducedState>> = Vec::new();
    let discovered = ShardedStateSet::new();
    if has_solution(seed_state) {
        return Vec::new();
    }
    pending[max_budget].push(seed_state);
    for budget in (1..=max_budget).rev() {
        let mut layer = std::mem::take(&mut pending[budget]);
        if layer.is_empty() {
            continue;
        }
        // Make the order of states within a layer independent of thread scheduling.
        layer.par_sort_unstable_by_key(|state| (state.effects, state.cuq));
        let has_solution = &has_solution;
        let discovered = &discovered;
        let children: Vec<ReducedState> = layer
            .par_iter()
            .with_min_len(64)
            .flat_map_iter(|parent| {
                let parent_budget = parent.steps_budget;
                parent
                    .transitions(settings)
                    .filter_map(move |(steps, full_child, _)| {
                        let step_budget =
                            NonZero::try_from(parent_budget.get().saturating_sub(steps)).ok()?;
                        if full_child.is_final(&settings.simulator_settings) {
                            return None;
                        }
                        Some(ReducedState::from_state(full_child, step_budget, settings))
                    })
                    .flat_map(|child| {
                        let cuq = child.cuq;
                        // Need to cover `cuq - 1` as well because of rounding.
                        (cuq.saturating_sub(1)..=cuq).map(move |cuq| ReducedState { cuq, ..child })
                    })
                    .filter(move |child| !has_solution(*child) && discovered.insert(*child))
            })
            .collect();
        for child in children {
            pending[usize::from(child.steps_budget.get())].push(child);
        }
        layers.push(layer);
    }
    layers.into_iter().rev().flatten().collect()
}

fn construct_solution<'alloc>(
    state: ReducedState,
    context: &StepLbSolverContext<'alloc>,
    curve_builder: &mut QualityCurveBuilder<i32>,
    get_solution: impl Fn(ReducedState) -> Option<QualityCurve<'alloc, i32>>,
    allocator: &BumpPoolGuard<'alloc>,
) -> Result<QualityCurve<'alloc, i32>, SolverException> {
    curve_builder.clear();
    for (steps, child_state, usage) in state.transitions(&context.settings) {
        if state.steps_budget.get() < steps {
            continue;
        }
        let new_step_budget = state.steps_budget.get() - steps;
        let progress = child_state.progress;
        let score = context.prices.score(&usage);
        if let Ok(new_step_budget) = NonZeroU8::try_from(new_step_budget)
            && !child_state.is_final(&context.settings.simulator_settings)
        {
            let child_state =
                ReducedState::from_state(child_state, new_step_budget, &context.settings);
            if let Some(child_curve) = get_solution(child_state) {
                curve_builder.push(child_curve, progress, score);
            } else {
                return Err(internal_error!(
                    "Required child state does not exist.",
                    context.settings,
                    state,
                    child_state
                ));
            }
        } else if progress != 0 {
            curve_builder.push_final(progress, score);
        }
    }
    let curve = curve_builder.finish(i32::MAX).ok_or_else(|| {
        internal_error!(
            "StepLbSolver state has no actions.",
            context.settings,
            state
        )
    })?;
    Ok(curve.copy_to(allocator))
}

fn solve_state_parallel<'alloc>(
    seed_state: ReducedState,
    context: &StepLbSolverContext<'alloc>,
    solved_states: &mut SolvedStates<'alloc>,
) -> Result<QualityCurve<'alloc, i32>, SolverException> {
    let unsolved_states = {
        let has_solution = |state| solved_states.contains_key(&state);
        discover_unsolved_states_parallel(seed_state, &context.settings, has_solution)
    };
    solved_states.reserve(unsolved_states.len());
    let mut idx_begin = 0;
    let mut idx_end = 0;
    while idx_begin < unsolved_states.len() {
        let current_step_budget = unsolved_states[idx_begin].steps_budget;
        while idx_end < unsolved_states.len()
            && unsolved_states[idx_end].steps_budget == current_step_budget
        {
            idx_end += 1;
        }
        let current_batch = &unsolved_states[idx_begin..idx_end];
        let current_batch_solutions = {
            let get_solution = |state| solved_states.get(&state).copied();
            current_batch
                .par_iter()
                .map_init(
                    || {
                        (
                            QualityCurveBuilder::new(&context.scale),
                            context.allocator.get(),
                        )
                    },
                    |(curve_builder, allocator), state| -> Result<_, SolverException> {
                        let solution = construct_solution(
                            *state,
                            context,
                            curve_builder,
                            get_solution,
                            allocator,
                        )?;
                        Ok((*state, solution))
                    },
                )
                .collect::<Result<Vec<_>, SolverException>>()?
        };
        solved_states.extend(current_batch_solutions);
        idx_begin = idx_end;
    }
    solved_states.get(&seed_state).copied().ok_or_else(|| {
        internal_error!(
            "State not found in memoization table after solving.",
            context.settings,
            seed_state
        )
    })
}

/// CP cost and restored units of 5 durability of each allowed action.
fn restorations(settings: &Settings) -> Vec<(u16, u16)> {
    // At least 5 durability is left before restoring, so the rest is the most to be restored.
    let max_restored = settings.max_durability.div_ceil(5) - 1;
    let mut restorations = Vec::new();
    if settings.is_action_allowed::<MasterMend>() {
        restorations.push((MasterMend::CP_COST, max_restored.min(6)));
    }
    if settings.is_action_allowed::<Manipulation>() {
        restorations.push((Manipulation::CP_COST, 8));
    }
    if settings.is_action_allowed::<ImmaculateMend>() {
        restorations.push((ImmaculateMend::CP_COST, max_restored));
    }
    restorations
}
