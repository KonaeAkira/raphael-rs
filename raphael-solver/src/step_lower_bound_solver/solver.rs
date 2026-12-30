use std::num::NonZeroU8;

use crate::{
    SolverException, SolverSettings,
    macros::internal_error,
    utils::{self, ProgressScale, QualityCurve, QualityCurveBuilder},
};

use bump_scope::BumpPool;
use raphael_sim::*;
use rayon::prelude::*;
use rustc_hash::FxHashMap;

use super::{
    state::{ReducedState, ResourceUsage, Template},
    template_graph::{Edge, NodeSet, TemplateGraph},
};

const MAX_PRICE_UPDATES: usize = 10;

type SolvedStates = FxHashMap<ReducedState, QualityCurve<'static, i32>>;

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
struct StepLbSolverContext {
    settings: SolverSettings,
    interrupt_signal: utils::AtomicFlag,
    initial_state: SimulationState,
    /// CP cost and restored units of 5 durability of each allowed action.
    restorations: Vec<(u16, u16)>,
    prices: Prices,
    largest_progress_increase: u16,
    scale: ProgressScale,
}

impl StepLbSolverContext {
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

pub struct StepLbSolver {
    context: StepLbSolverContext,
    graph: TemplateGraph,
    solved_states: SolvedStates,
    allocator: BumpPool,
    precomputed_budget: Option<u8>,
}

impl StepLbSolver {
    pub fn new(mut settings: SolverSettings, interrupt_signal: utils::AtomicFlag) -> Self {
        let initial_state = SimulationState::new(&settings.simulator_settings);
        let restorations = restorations(&settings.simulator_settings);
        Template::optimize_settings(&mut settings.simulator_settings);
        Self {
            context: StepLbSolverContext {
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
            graph: TemplateGraph::default(),
            solved_states: SolvedStates::default(),
            allocator: BumpPool::default(),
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
            self.clear_solved_states();
            initial_step_lb = self.solve_step_lower_bound(initial_state, initial_step_lb)?;
        }
        self.precomputed_budget = Some(initial_step_lb);
        Ok(())
    }

    fn clear_solved_states(&mut self) {
        self.solved_states.clear();
        self.allocator.reset_to_start();
    }

    /// Returns what a macro with the best score gains and spends.
    fn best_macro(&self, step_budget: NonZeroU8) -> Option<ResourceUsage> {
        let context = &self.context;
        let get = |state: ReducedState, missing_progress: u16| {
            (self.solved_states.get(&state)?).get(missing_progress, &context.scale)
        };
        let template = Template::from_state(context.initial_state, step_budget, &context.settings);
        let mut state = ReducedState {
            step_budget,
            id: self.graph.get_id(template)?,
        };
        let mut missing_progress = context.settings.max_progress();
        let mut macro_usage = ResourceUsage::default();
        loop {
            let score = get(state, missing_progress)?;
            let (child, new_missing_progress, usage) = (self.graph.nodes()[state.id].edges.iter())
                .find_map(|edge| {
                    let missing_progress =
                        (context.scale).missing_after(missing_progress, edge.progress);
                    let step_budget = state.step_budget.get().checked_sub(edge.steps)?;
                    let child = self.child_state(edge, step_budget);
                    let child_score = match child {
                        Some(child) => get(child, missing_progress)?,
                        None if missing_progress == 0 => 0,
                        None => return None,
                    };
                    (child_score + context.prices.score(&edge.usage) == score).then_some((
                        child,
                        missing_progress,
                        edge.usage,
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

    fn child_state(&self, edge: &Edge, child_step_budget: u8) -> Option<ReducedState> {
        let step_budget = NonZeroU8::new(child_step_budget)?;
        Some(ReducedState {
            step_budget,
            id: self.graph.limited_id(edge.child?, step_budget),
        })
    }

    fn solve_reachable_states(&mut self, state: ReducedState) -> Result<(), SolverException> {
        let states = self.find_unsolved_states(state);
        for group in (states.chunk_by(|a, b| a.step_budget == b.step_budget)).rev() {
            self.solved_states.extend(self.solve_group(group)?);
        }
        Ok(())
    }

    fn find_unsolved_states(&mut self, state: ReducedState) -> Vec<ReducedState> {
        let mut states = Vec::new();
        let mut queue = vec![NodeSet::default(); usize::from(state.step_budget.get()) + 1];
        queue[usize::from(state.step_budget.get())].insert(state.id);
        for step_budget in (1..=state.step_budget.get())
            .rev()
            .filter_map(NonZeroU8::new)
        {
            let nodes = std::mem::take(&mut queue[usize::from(step_budget.get())]);
            let mut unsolved = NodeSet::default();
            for id in nodes.into_ids() {
                // Need to cover `cuq - 1` as well because of rounding.
                for template in self.graph.nodes()[id].template.rounding_variants() {
                    let id = self.graph.get_id_or_insert(template);
                    if !(self.solved_states).contains_key(&ReducedState { step_budget, id }) {
                        unsolved.insert(id);
                    }
                }
            }
            let ids = unsolved.into_ids();
            for &id in &ids {
                self.graph.add_edges(id, &self.context.settings);
                for edge in &self.graph.nodes()[id].edges {
                    let child_step_budget = step_budget.get().saturating_sub(edge.steps);
                    if let Some(child) = self.child_state(edge, child_step_budget) {
                        queue[usize::from(child.step_budget.get())].insert(child.id);
                    }
                }
            }
            states.extend((ids.into_iter()).map(|id| ReducedState { step_budget, id }));
        }
        states
    }

    fn solve_group(
        &self,
        group: &[ReducedState],
    ) -> Result<Vec<(ReducedState, QualityCurve<'static, i32>)>, SolverException> {
        let create_worker_data = || {
            (
                QualityCurveBuilder::new(&self.context.scale),
                self.allocator.get(),
            )
        };
        group
            .par_iter()
            .with_min_len(16)
            .map_init(create_worker_data, |(curve_builder, allocator), &state| {
                let curve = self.solve_state(state, curve_builder)?;
                let curve = curve.copy_to(allocator);
                // SAFETY: `allocator` is only reset or dropped together with `solved_states`,
                // and solved states never leave the solver.
                let curve = unsafe {
                    std::mem::transmute::<QualityCurve<'_, i32>, QualityCurve<'static, i32>>(curve)
                };
                Ok((state, curve))
            })
            .collect()
    }

    fn solve_state<'a>(
        &self,
        state: ReducedState,
        curve_builder: &'a mut QualityCurveBuilder<i32>,
    ) -> Result<QualityCurve<'a, i32>, SolverException> {
        let node = &self.graph.nodes()[state.id];
        curve_builder.clear();
        for edge in &node.edges {
            let Some(child_step_budget) = state.step_budget.get().checked_sub(edge.steps) else {
                continue;
            };
            let score = self.context.prices.score(&edge.usage);
            if let Some(child) = self.child_state(edge, child_step_budget) {
                let child_curve = self.get_curve(child)?;
                curve_builder.push(child_curve, edge.progress, score);
            } else if edge.progress != 0 {
                curve_builder.push_final(edge.progress, score);
            }
        }
        curve_builder.finish(i32::MAX).ok_or_else(|| {
            internal_error!(
                "StepLbSolver state has no actions.",
                self.context.settings,
                node.template,
                state.step_budget
            )
        })
    }

    fn get_curve(&self, state: ReducedState) -> Result<QualityCurve<'_, i32>, SolverException> {
        self.solved_states.get(&state).copied().ok_or_else(|| {
            internal_error!(
                "State missing from StepLbSolver solved states.",
                self.context.settings,
                self.graph.nodes()[state.id].template,
                state.step_budget
            )
        })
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
        let template = Template::from_state(state, step_budget, &self.context.settings);
        let reduced_state = ReducedState {
            step_budget,
            id: self.graph.get_id_or_insert(template),
        };
        if !self.solved_states.contains_key(&reduced_state) {
            self.solve_reachable_states(reduced_state)?;
        }
        let curve = self.get_curve(reduced_state)?;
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
            let template = Template::from_state(state, step_budget, &self.context.settings);
            let Some(curve) = (self.graph.get_id(template))
                .and_then(|id| self.solved_states.get(&ReducedState { step_budget, id }))
            else {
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
