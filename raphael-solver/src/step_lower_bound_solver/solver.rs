use std::num::{NonZero, NonZeroU8};

use crate::{
    SolverException, SolverSettings,
    actions::{FULL_SEARCH_ACTIONS, use_action_combo},
    macros::internal_error,
    utils::{self, ParetoFrontBuilder, ParetoValue, compute_iq_quality_lut},
};

use bump_scope::{BumpPool, BumpPoolGuard};
use raphael_sim::*;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use super::state::ReducedState;

pub type ParetoFront = nunny::Slice<ParetoValue>;
pub type SolvedStates<'alloc> = FxHashMap<ReducedState, &'alloc ParetoFront>;

#[derive(Default, Debug, Clone, Copy)]
pub struct StepLbSolverStats {
    pub states: usize,
    pub values: usize,
}

#[derive(Clone)]
struct StepLbSolverContext<'alloc> {
    allocator: &'alloc BumpPool,
    settings: SolverSettings,
    interrupt_signal: utils::AtomicFlag,
    iq_quality_lut: [u16; 11],
    largest_progress_increase: u16,
}

pub struct StepLbSolver<'alloc> {
    context: StepLbSolverContext<'alloc>,
    solved_states: SolvedStates<'alloc>,
    precomputed_budget: Option<u8>,
}

pub struct StepLbSolverShard<'main, 'alloc> {
    context: &'main StepLbSolverContext<'alloc>,
    shared_states: &'main SolvedStates<'alloc>,
}

impl<'alloc> StepLbSolver<'alloc> {
    pub fn new(
        mut settings: SolverSettings,
        interrupt_signal: utils::AtomicFlag,
        allocator: &'alloc BumpPool,
    ) -> Self {
        let iq_quality_lut = compute_iq_quality_lut(&settings);
        settings.simulator_settings.adversarial = false;
        ReducedState::optimize_action_mask(&mut settings.simulator_settings);
        Self {
            context: StepLbSolverContext {
                allocator,
                settings,
                interrupt_signal,
                iq_quality_lut,
                largest_progress_increase: utils::maximum_muscle_memory_utilization(
                    &settings.simulator_settings,
                ),
            },
            solved_states: SolvedStates::default(),
            precomputed_budget: None,
        }
    }

    pub fn create_shard<'main>(&'main self) -> StepLbSolverShard<'main, 'alloc> {
        StepLbSolverShard {
            context: &self.context,
            shared_states: &self.solved_states,
        }
    }

    pub fn precompute(&mut self) -> Result<(), SolverException> {
        let initial_state = SimulationState::new(&self.context.settings.simulator_settings);
        let initial_step_lb = self.step_lower_bound(initial_state, 0)?;
        self.precomputed_budget = Some(initial_step_lb);
        Ok(())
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
        let initial_state = SimulationState::new(&self.context.settings.simulator_settings);
        for budget in precomputed_budget.saturating_add(1)..=total_budget {
            if self.context.interrupt_signal.is_set() {
                return Err(SolverException::Interrupted);
            }
            self.quality_upper_bound(initial_state, NonZeroU8::new(budget).unwrap())?;
            self.precomputed_budget = Some(budget);
        }
        Ok(())
    }

    pub fn step_lower_bound(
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
            .is_none_or(|quality_ub| quality_ub < self.context.settings.max_quality())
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
    ) -> Result<Option<u16>, SolverException> {
        let mut required_progress = self.context.settings.max_progress() - state.progress;
        if state.effects.muscle_memory() != 0 {
            // Assume MuscleMemory can be used to its max potential and remove the effect
            // to reduce the number of states that need to be solved.
            required_progress =
                required_progress.saturating_sub(self.context.largest_progress_increase);
            state.effects.set_muscle_memory(0);
        }
        let reduced_state = ReducedState::from_state(state, step_budget);
        let pareto_front = if let Some(solution) = self.solved_states.get(&reduced_state).copied() {
            solution
        } else {
            solve_state_parallel(reduced_state, &self.context, &mut self.solved_states)?
        };
        let idx = pareto_front.partition_point(|value| value.progress < required_progress);
        let quality_ub = pareto_front.get(idx).map(|v| state.quality + v.quality);
        Ok(quality_ub)
    }

    pub fn runtime_stats(&self) -> StepLbSolverStats {
        StepLbSolverStats {
            states: self.solved_states.len(),
            values: self.solved_states.values().map(|value| value.len()).sum(),
        }
    }
}

impl<'main, 'alloc> StepLbSolverShard<'main, 'alloc> {
    /// This function never solves any states. It only looks up already-solved states. In case a
    /// state is missing from the shared solved states, the current step budget is returned.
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
            let reduced_state = ReducedState::from_state(state, step_budget);
            let Some(pareto_front) = self.shared_states.get(&reduced_state) else {
                return Ok(step_budget.get());
            };
            let idx = pareto_front.partition_point(|value| value.progress < required_progress);
            let quality_ub = pareto_front
                .get(idx)
                .map(|value| state.quality.saturating_add(value.quality));
            if quality_ub
                .is_some_and(|quality_ub| quality_ub >= self.context.settings.max_quality())
            {
                return Ok(step_budget.get());
            }
            match step_budget.checked_add(1) {
                Some(new_step_budget) => step_budget = new_step_budget,
                None => return Ok(u8::MAX),
            }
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
        layer.par_sort_unstable_by_key(|state| (state.durability, state.effects));
        let has_solution = &has_solution;
        let discovered = &discovered;
        let children: Vec<ReducedState> = layer
            .par_iter()
            .with_min_len(64)
            .flat_map_iter(|parent| {
                let full_parent = parent.to_state();
                let parent_budget = parent.steps_budget;
                FULL_SEARCH_ACTIONS.into_iter().filter_map(move |action| {
                    let step_budget =
                        NonZero::try_from(parent_budget.get().saturating_sub(action.steps()))
                            .ok()?;
                    let full_child = use_action_combo(settings, full_parent, action).ok()?;
                    if full_child.is_final(&settings.simulator_settings) {
                        return None;
                    }
                    let child = ReducedState::from_state(full_child, step_budget);
                    (!has_solution(child) && discovered.insert(child)).then_some(child)
                })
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
    pf_builder: &mut ParetoFrontBuilder,
    get_solution: impl Fn(ReducedState) -> Option<&'alloc ParetoFront>,
    allocator: &BumpPoolGuard<'alloc>,
) -> Result<&'alloc ParetoFront, SolverException> {
    let min_quality = context.iq_quality_lut[usize::from(state.effects.inner_quiet())];
    let cutoff = ParetoValue::new(
        context.settings.max_progress(),
        context.settings.max_quality().saturating_sub(min_quality),
    );
    pf_builder.initialize_with_cutoff(cutoff);
    for action in FULL_SEARCH_ACTIONS {
        if state.steps_budget.get() < action.steps() {
            continue;
        }
        let new_step_budget = state.steps_budget.get() - action.steps();
        if let Ok(child_state) = use_action_combo(&context.settings, state.to_state(), action) {
            let action_value = ParetoValue::new(child_state.progress, child_state.quality);
            if let Ok(new_step_budget) = NonZeroU8::try_from(new_step_budget)
                && !child_state.is_final(&context.settings.simulator_settings)
            {
                let child_state = ReducedState::from_state(child_state, new_step_budget);
                if let Some(pareto_front) = get_solution(child_state) {
                    pf_builder.push_slice(
                        pareto_front
                            .iter()
                            .map(|value| value.saturating_add(action_value)),
                    );
                } else {
                    return Err(internal_error!(
                        "Required child state does not exist.",
                        context.settings,
                        action,
                        state,
                        child_state
                    ));
                }
            } else if action_value.progress != 0 {
                pf_builder.push(action_value);
            }
        }
    }
    allocator
        .alloc_slice_copy(pf_builder.result_as_slice())
        .into_ref()
        .try_into()
        .map_err(|_| {
            internal_error!(
                "Solver produced empty Pareto front.",
                context.settings,
                state
            )
        })
}

fn solve_state_parallel<'alloc>(
    seed_state: ReducedState,
    context: &StepLbSolverContext<'alloc>,
    solved_states: &mut SolvedStates<'alloc>,
) -> Result<&'alloc ParetoFront, SolverException> {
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
                    || (ParetoFrontBuilder::new(), context.allocator.get()),
                    |(pf_builder, allocator), state| -> Result<_, SolverException> {
                        let solution = construct_solution(
                            *state,
                            context,
                            pf_builder,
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
